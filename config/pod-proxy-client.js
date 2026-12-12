#!/usr/bin/env node
"use strict";

// The `pod` command. Everything that touches Runpod happens in the host-side
// bridge; this client relays commands to it and runs the real ssh and scp with
// the per-pod files the bridge puts in the read-only runtime directory.

const fs = require("fs");
const net = require("net");
const os = require("os");
const { spawn } = require("child_process");

const RUNTIME_DIR = "/run/claude-sandbox";
const SOCKET_PATH = RUNTIME_DIR + "/pod-proxy.sock";
// /usr/local/bin/ssh is the sandbox's Git fetch bridge, not an SSH client.
const SSH = "/usr/bin/ssh";
const SCP = "/usr/bin/scp";
const POD_PATH = /^([a-z][a-z0-9-]{0,31}):/;
// scp takes anything with a colon before the first slash as a remote path.
const REMOTE_PATH = /^[^/]*:/;

function fail(message) {
  process.stderr.write("pod: " + message + "\n");
  process.exit(1);
}

if (!fs.existsSync(SOCKET_PATH)) {
  fail("sandbox was not launched with --pod");
}

function request(args) {
  return new Promise((resolve) => {
    const chunks = [];
    const socket = net.createConnection(SOCKET_PATH, () => {
      socket.write(JSON.stringify({ args }) + "\n");
    });
    socket.on("data", (chunk) => chunks.push(chunk));
    socket.on("end", () => {
      try {
        resolve(JSON.parse(Buffer.concat(chunks).toString()));
      } catch (error) {
        fail("unreadable answer from the pod bridge: " + error.message);
      }
    });
    socket.on("error", (error) => {
      fail("could not reach the pod bridge: " + error.message);
    });
  });
}

function print(response) {
  process.stdout.write(response.stdout || "");
  process.stderr.write(response.stderr || "");
}

function finish(response) {
  print(response);
  process.exitCode = response.exit_code;
}

async function wait(name) {
  for (;;) {
    const response = await request(["wait", name]);
    if (!response.retry) {
      finish(response);
      return;
    }
    print(response);
  }
}

async function launch(args) {
  const response = await request(args);
  if (response.exit_code !== 0) {
    finish(response);
    return;
  }
  print(response);
  await wait(args[1]);
}

// Resets the lease and returns the pod's ssh configuration file.
async function connect(name) {
  const response = await request(["connect", name]);
  if (response.exit_code !== 0) {
    print(response);
    process.exit(response.exit_code);
  }
  print(response);
  return RUNTIME_DIR + "/pods/" + name + "/ssh_config";
}

function run(program, args, name) {
  const child = spawn(program, args, { stdio: "inherit" });
  // Wait for the child to end on these, and pass them on in case they were
  // sent to this process alone.
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.on(signal, () => child.kill(signal));
  }
  child.on("error", (error) => fail("could not run " + program + ": " + error.message));
  child.on("exit", (code, signal) => {
    if (signal) {
      process.exit(128 + (os.constants.signals[signal] || 0));
    }
    if (code === 255) {
      process.stderr.write(
        "pod: the connection failed or was lost; `pod info " + name +
          "` says whether the pod still exists\n",
      );
    }
    process.exit(code);
  });
}

async function ssh(args) {
  const [name, ...rest] = args;
  if (!name || name.startsWith("-")) {
    fail("usage: pod ssh NAME [SSH-OPTION...] [COMMAND...]");
  }
  // ssh parses options after the host as well, up to the command.
  run(SSH, ["-F", await connect(name), name, ...rest], name);
}

async function cp(args) {
  const paths = args.filter((arg) => arg !== "-r");
  const pods = [...new Set(paths.map((path) => (path.match(POD_PATH) || [])[1]).filter(Boolean))];
  const invalid = (path) =>
    path.startsWith("-") || (REMOTE_PATH.test(path) && !POD_PATH.test(path));
  if (paths.length < 2 || pods.length !== 1 || paths.some(invalid)) {
    fail(
      "usage: pod cp SOURCE... TARGET, where one side is NAME:PATH in a single pod\n" +
        "(directories are copied whole; write a local path with a colon as ./PATH)",
    );
  }
  run(SCP, ["-r", "-F", await connect(pods[0]), "--", ...paths], pods[0]);
}

const args = process.argv.slice(2);
if (args[0] === "launch") {
  launch(args);
} else if (args[0] === "wait" && args.length === 2) {
  wait(args[1]);
} else if (args[0] === "ssh") {
  ssh(args.slice(1));
} else if (args[0] === "cp") {
  cp(args.slice(1));
} else {
  request(args).then(finish);
}
