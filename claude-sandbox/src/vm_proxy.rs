use flate2::Compression;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, process, thread};
use tar::Builder;

use crate::gh_proxy::{open_untrusted_path, proc_fd_path};
use crate::incus_console::{self, ConsoleSession, WebSocket};
use crate::logging::log_line;
use crate::{proxy_log, proxy_socket};

const REMOTE: &str = "claude-sandbox";
const PROJECT: &str = "claude-sandbox";
const COMMAND_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const EXEC_OUTPUT_LIMIT: usize = 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const LONG_LAUNCH_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const IMPORT_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const SCREEN_START_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_IMPORT_SIZE: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_MAX_ISO_SIZE: u64 = 16 * 1024 * 1024 * 1024;
const DEFAULT_MAX_MEDIA: usize = 16;
const DEFAULT_MAX_REQUESTS: usize = 16;
const DEFAULT_MAX_RELAY_CONNECTIONS: usize = 32;
const DEFAULT_MAX_PIPES: usize = 8;
const PIPE_FRAME_LIMIT: usize = 64 * 1024;
const PIPE_CHUNK: usize = 32 * 1024;
const FRAME_STDIN: u8 = 0;
const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_EXIT: u8 = 3;
const FRAME_STDIN_EOF: u8 = 4;
const FRAME_HEARTBEAT: u8 = 5;
const PIPE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const PERSISTENT_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const LAST_USED_KEY: &str = "user.claude-sandbox.last-used";
const IDLE_STOP_KEY: &str = "user.claude-sandbox.idle-stop";
const IDLE_DELETE_KEY: &str = "user.claude-sandbox.idle-delete";
const DEFAULT_IDLE_STOP: u64 = 6 * 3600;
const DEFAULT_IDLE_DELETE: u64 = 24 * 3600;
const MIN_IDLE: u64 = 3600;
const MAX_IDLE_STOP: u64 = 7 * 24 * 3600;
const MAX_IDLE_DELETE: u64 = 30 * 24 * 3600;
const REAP_INTERVAL: Duration = Duration::from_secs(60);
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);

const HELP: &str = "vm - restricted Incus virtual-machine bridge\n\
\n\
Usage:\n\
  vm help\n\
  vm status\n\
  vm list [--json]\n\
  vm info NAME [--json]\n\
  vm launch NAME (--image images:ALIAS | --image LOCAL | --iso MEDIA) [--cpus N] [--memory SIZE] [--disk SIZE] [--no-secureboot] [--no-tpm] [--persistent] [--idle-stop DURATION] [--idle-delete DURATION]\n\
  vm start NAME           boot a stopped persistent VM\n\
  vm stop NAME [--force]\n\
  vm restart NAME [--force]\n\
  vm delete NAME\n\
  vm eject NAME           detach the installer ISO, even while the VM runs\n\
  vm screen NAME          print the VM's spice+unix:// display address\n\
  vm view NAME            open that display full-screen on the sandbox X display\n\
  vm exec NAME [--timeout SECS] -- CMD [ARG...]\n\
  vm pipe NAME -- CMD [ARG...]   stream stdin/stdout to a guest command\n\
  vm pipe NAME COMMAND...        same, run through the guest's sh like ssh does\n\
  vm console-log NAME\n\
  vm import PATH NAME\n\
  vm media [--json]\n\
  vm media-delete NAME\n\
\n\
VMs are ephemeral by default: stopping one deletes it and its disk.\n\
--persistent VMs keep their disk when stopped, are stopped when the sandbox exits,\n\
and remain until `vm delete`.\n\
VMs get a virtual TPM 2.0 unless launched with --no-tpm.\n\
Every command naming a VM counts as use. A VM idle for --idle-stop (default 6h)\n\
is stopped, which deletes an ephemeral one; a persistent VM idle for\n\
--idle-delete (default 24h) is deleted. DURATION is N followed by m, h or d,\n\
from 1h; --idle-stop is at most 7d and --idle-delete at most 30d.\n\
exec and pipe need the Incus agent, which images: VMs have and ISO installs do not.\n\
pipe has no timeout and keeps the VM in use while it runs; it works as an\n\
rsync remote shell: rsync -e 'vm pipe' DIR/ NAME:/DEST/\n\
console-log requires an Incus server newer than 6.0.0 for VMs.\n";

#[derive(Deserialize)]
struct Request {
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Serialize)]
struct Response {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

impl Response {
    fn ok(stdout: impl Into<String>) -> Self {
        Self {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("vm: {}\n", message.into()),
        }
    }
}

struct CommandOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

enum CommandInput {
    Null,
    Bytes(Vec<u8>),
    File(File),
}

#[derive(Clone)]
struct Relay {
    session: Arc<ConsoleSession>,
    socket_path: PathBuf,
    connections: Arc<Mutex<HashMap<u64, RelayConnection>>>,
    stopping: Arc<AtomicBool>,
}

struct RelayConnection {
    client: UnixStream,
    upstream: Option<Arc<WebSocket>>,
}

struct Snapshot {
    path: PathBuf,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct LaunchClaim {
    names: Arc<Mutex<HashSet<String>>>,
    name: String,
}

impl Drop for LaunchClaim {
    fn drop(&mut self) {
        self.names
            .lock()
            .expect("launch lock poisoned")
            .remove(&self.name);
    }
}

/// Marks a VM as in use for the length of one command and records the use
/// in its Incus config at both ends, so long commands count as activity.
struct VmUse {
    bridge: IncusBridge,
    name: String,
}

impl Drop for VmUse {
    fn drop(&mut self) {
        self.bridge.touch(&self.name);
        let mut uses = self.bridge.uses.lock().expect("use lock poisoned");
        if let Some(count) = uses.active.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                uses.active.remove(&self.name);
            }
        }
    }
}

/// Commands in flight per VM, and VMs the reaper has claimed. Both live under
/// one lock so a command and an idle stop can never overlap on the same VM.
#[derive(Default)]
struct Uses {
    active: HashMap<String, usize>,
    reaping: HashSet<String>,
}

struct ReapClaim {
    bridge: IncusBridge,
    name: String,
}

impl Drop for ReapClaim {
    fn drop(&mut self) {
        self.bridge
            .uses
            .lock()
            .expect("use lock poisoned")
            .reaping
            .remove(&self.name);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reap {
    Stop,
    Delete,
}

pub(crate) struct RequestSlot(pub(crate) Arc<AtomicUsize>);

struct PipeStart {
    name: String,
    command: Vec<String>,
    _use: VmUse,
    _slot: RequestSlot,
}

impl Drop for RequestSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
pub(crate) struct IncusBridge {
    incus_bin: Arc<Mutex<Option<PathBuf>>>,
    conf_dir: PathBuf,
    remote: &'static str,
    project: &'static str,
    workspace_root: PathBuf,
    runtime_dir: PathBuf,
    snapshot_dir: PathBuf,
    max_import_size: u64,
    max_iso_size: u64,
    max_media: usize,
    max_relay_connections: usize,
    relay_idle_timeout: Duration,
    max_pipes: usize,
    pipes: Arc<AtomicUsize>,
    relays: Arc<Mutex<HashMap<String, Relay>>>,
    relay_start: Arc<Mutex<()>>,
    import_lock: Arc<Mutex<()>>,
    launching: Arc<Mutex<HashSet<String>>>,
    uses: Arc<Mutex<Uses>>,
    touched: Arc<Mutex<HashMap<String, Instant>>>,
    healthy: Arc<AtomicBool>,
    cleaned: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchSource {
    PublicImage(String),
    LocalImage(String),
    Iso(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LaunchOptions {
    name: String,
    source: LaunchSource,
    cpus: u8,
    memory: String,
    disk: String,
    no_secureboot: bool,
    persistent: bool,
    no_tpm: bool,
    idle_stop: u64,
    idle_delete: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum VmCommand {
    Help,
    Status,
    List {
        json: bool,
    },
    Info {
        name: String,
        json: bool,
    },
    Launch(LaunchOptions),
    Start {
        name: String,
    },
    Stop {
        name: String,
        force: bool,
    },
    Restart {
        name: String,
        force: bool,
    },
    Delete {
        name: String,
    },
    Eject {
        name: String,
    },
    Screen {
        name: String,
    },
    Exec {
        name: String,
        timeout: Duration,
        command: Vec<String>,
    },
    Pipe {
        name: String,
        command: Vec<String>,
    },
    ConsoleLog {
        name: String,
    },
    Import {
        path: String,
        name: String,
    },
    Media {
        json: bool,
    },
    MediaDelete {
        name: String,
    },
}

impl VmCommand {
    /// The VM whose idle clock this command resets.
    fn used_vm(&self) -> Option<&str> {
        match self {
            Self::Info { name, .. }
            | Self::Start { name }
            | Self::Stop { name, .. }
            | Self::Restart { name, .. }
            | Self::Eject { name }
            | Self::Screen { name }
            | Self::Exec { name, .. }
            | Self::Pipe { name, .. }
            | Self::ConsoleLog { name } => Some(name),
            _ => None,
        }
    }
}

impl IncusBridge {
    fn new(home: &Path, workspace_root: &Path, runtime_dir: &Path) -> Self {
        let workspace_root =
            fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        Self {
            incus_bin: Arc::new(Mutex::new(find_executable("incus"))),
            conf_dir: home.join(".claude-sandbox/incus"),
            remote: REMOTE,
            project: PROJECT,
            workspace_root,
            runtime_dir: runtime_dir.to_path_buf(),
            snapshot_dir: home.join(".claude-sandbox/vm-import"),
            max_import_size: DEFAULT_MAX_IMPORT_SIZE,
            max_iso_size: DEFAULT_MAX_ISO_SIZE,
            max_media: DEFAULT_MAX_MEDIA,
            max_relay_connections: DEFAULT_MAX_RELAY_CONNECTIONS,
            relay_idle_timeout: DEFAULT_RELAY_IDLE_TIMEOUT,
            max_pipes: DEFAULT_MAX_PIPES,
            pipes: Arc::new(AtomicUsize::new(0)),
            relays: Arc::new(Mutex::new(HashMap::new())),
            relay_start: Arc::new(Mutex::new(())),
            import_lock: Arc::new(Mutex::new(())),
            launching: Arc::new(Mutex::new(HashSet::new())),
            uses: Arc::new(Mutex::new(Uses::default())),
            touched: Arc::new(Mutex::new(HashMap::new())),
            healthy: Arc::new(AtomicBool::new(false)),
            cleaned: Arc::new(AtomicBool::new(false)),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    fn refresh_incus_bin(&self) -> Option<PathBuf> {
        if let Some(path) = self
            .incus_bin
            .lock()
            .expect("incus path lock poisoned")
            .clone()
        {
            return Some(path);
        }
        let found = find_executable("incus");
        *self.incus_bin.lock().expect("incus path lock poisoned") = found.clone();
        found
    }

    fn command(&self) -> Result<Command, String> {
        let incus_bin = self
            .incus_bin
            .lock()
            .expect("incus path lock poisoned")
            .clone()
            .ok_or_else(|| "Incus client was not found in PATH".to_string())?;
        let home = self
            .conf_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(Path::new("/"));
        let mut command = Command::new(incus_bin);
        command
            .env_clear()
            .env("INCUS_CONF", &self.conf_dir)
            .env("LC_ALL", "C")
            .env("HOME", home)
            .env("PATH", "/nonexistent")
            .current_dir("/");
        Ok(command)
    }

    fn run_command(
        &self,
        args: &[String],
        input: CommandInput,
        timeout: Duration,
        limit: usize,
    ) -> Result<CommandOutput, String> {
        let mut command = self.command()?;
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match &input {
            CommandInput::Null => {
                command.stdin(Stdio::null());
            }
            CommandInput::Bytes(_) => {
                command.stdin(Stdio::piped());
            }
            CommandInput::File(file) => {
                command
                    .stdin(Stdio::from(file.try_clone().map_err(|error| {
                        format!("could not clone import file: {error}")
                    })?));
            }
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to execute Incus client: {error}"))?;

        let stdin_thread = match input {
            CommandInput::Bytes(bytes) => child.stdin.take().map(|mut stdin| {
                thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                })
            }),
            _ => None,
        };
        let stdout = child.stdout.take().expect("piped stdout missing");
        let stderr = child.stderr.take().expect("piped stderr missing");
        let stdout_thread = thread::spawn(move || read_capped(stdout, limit, "stdout"));
        let stderr_thread = thread::spawn(move || read_capped(stderr, limit, "stderr"));

        let deadline = Instant::now() + timeout;
        let (status, timed_out) = loop {
            match child.try_wait() {
                Ok(Some(status)) => break (status, false),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Ok(None) => {
                    let _ = child.kill();
                    let status = child.wait().map_err(|error| {
                        format!("failed waiting for timed-out Incus client: {error}")
                    })?;
                    break (status, true);
                }
                Err(error) => return Err(format!("failed waiting for Incus client: {error}")),
            }
        };
        if let Some(handle) = stdin_thread {
            let _ = handle.join();
        }
        let stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();
        Ok(CommandOutput {
            status,
            stdout,
            stderr,
            timed_out,
        })
    }

    fn query(&self, path: &str, timeout: Duration) -> Result<Value, String> {
        // `incus query` selects projects through the URL, not a --project flag.
        let args = vec!["query".to_string(), format!("{}:{}", self.remote, path)];
        let output = self.run_command(&args, CommandInput::Null, timeout, COMMAND_OUTPUT_LIMIT)?;
        if output.timed_out {
            return Err(format!(
                "Incus query timed out after {}s",
                timeout.as_secs()
            ));
        }
        if !output.status.success() {
            return Err(output_error(&output));
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("Incus returned invalid JSON: {error}"))?;
        Ok(unwrap_metadata(value))
    }

    fn preflight_report(&self) -> String {
        self.preflight_report_inner(true)
    }

    fn preflight_report_inner(&self, refresh_binary: bool) -> String {
        let mut lines = Vec::new();
        let incus = if refresh_binary {
            self.refresh_incus_bin()
        } else {
            self.incus_bin
                .lock()
                .expect("incus path lock poisoned")
                .clone()
        };
        if incus.is_some() {
            lines.push("OK   Incus client found in PATH".to_string());
        } else {
            lines.push("FAIL Incus client not found in PATH; install it with `sudo apt install incus-client` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
        }

        let workspace = canonicalize_for_comparison(&self.workspace_root);
        let conf_dir = canonicalize_for_comparison(&self.conf_dir);
        let snapshot_dir = canonicalize_for_comparison(&self.snapshot_dir);
        if paths_overlap(&workspace, &conf_dir) || paths_overlap(&workspace, &snapshot_dir) {
            lines.push("FAIL the workspace overlaps ~/.claude-sandbox private VM bridge state; this exposes the Incus client key to the agent, so launch claude-sandbox from a project directory instead of your home directory".to_string());
        } else {
            lines.push("OK   Workspace does not overlap private VM bridge state".to_string());
        }

        if !self.conf_dir.is_dir() {
            lines.push(format!(
                "FAIL {} is missing; run `INCUS_CONF=~/.claude-sandbox/incus incus remote add claude-sandbox <token>` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)",
                self.conf_dir.display()
            ));
        } else if incus.is_none() {
            lines.push("FAIL cannot check the claude-sandbox remote until the Incus client is installed (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
        } else if client_config_has_remote(&self.conf_dir, self.remote) {
            lines.push(format!(
                "OK   {} contains the claude-sandbox remote",
                self.conf_dir.display()
            ));
        } else {
            lines.push(format!(
                "FAIL {} does not contain the claude-sandbox remote; run `INCUS_CONF=~/.claude-sandbox/incus incus remote add claude-sandbox <token>` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)",
                self.conf_dir.display()
            ));
        }

        if incus.is_some() && self.conf_dir.is_dir() {
            match self.query("/1.0", Duration::from_secs(10)) {
                Ok(server) if server.get("auth").and_then(Value::as_str) == Some("trusted") => {
                    lines.push("OK   Incus server is reachable and the client certificate is trusted".to_string());
                }
                Ok(_) => lines.push("FAIL Incus server does not trust this client certificate; recreate the remote with `INCUS_CONF=~/.claude-sandbox/incus incus remote add claude-sandbox <token>` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string()),
                Err(error) if connection_refused(&error) => lines.push("FAIL Incus HTTPS listener is unreachable; run `incus config set core.https_address 127.0.0.1:8443` as an Incus admin (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string()),
                Err(error) if certificate_not_trusted(&error) => lines.push("FAIL Incus server does not trust this client certificate; recreate the remote with `INCUS_CONF=~/.claude-sandbox/incus incus remote add claude-sandbox <token>` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string()),
                Err(error) => lines.push(format!("FAIL Incus server/certificate check failed: {}; recreate the restricted trust token and remote (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)", one_line(&error))),
            }

            // Incus filters the project list to what the certificate may view, so a
            // confined certificate sees exactly its own project and nothing else.
            match self.query("/1.0/projects?recursion=1", Duration::from_secs(10)) {
                Ok(projects) => match visible_projects(&projects) {
                    Some(names) if names == [self.project] => lines.push("OK   Client certificate is confined to the claude-sandbox project".to_string()),
                    Some(names) if names.iter().any(|name| *name != self.project) => lines.push(format!("FAIL the client certificate can also see other projects ({}); remove it with `incus config trust remove <fingerprint>` and add a replacement using `incus config trust add claude-sandbox --restricted --projects claude-sandbox` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)", names.join(", "))),
                    Some(_) => lines.push("FAIL the client certificate cannot see the claude-sandbox project; create the project, then add a certificate using `incus config trust add claude-sandbox --restricted --projects claude-sandbox` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string()),
                    None => lines.push("FAIL could not verify certificate confinement: unexpected project list from Incus (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string()),
                },
                Err(error) => lines.push(format!("FAIL could not verify certificate confinement: {} (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)", one_line(&error))),
            }

            match self.query(
                "/1.0/projects/claude-sandbox?project=claude-sandbox",
                Duration::from_secs(10),
            ) {
                Ok(project) => {
                    let config = project.get("config").and_then(Value::as_object);
                    if config.and_then(|value| value.get("restricted")).and_then(Value::as_str)
                        == Some("true")
                    {
                        lines.push("OK   Project claude-sandbox is readable and restricted".to_string());
                    } else {
                        lines.push("FAIL project claude-sandbox is not restricted; run `incus project set claude-sandbox restricted=true limits.virtual-machines=<n> limits.cpu=<n> limits.memory=<size> limits.disk=<size>` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
                    }

                    let disabled_features: Vec<&str> = [
                        "features.images",
                        "features.storage.volumes",
                        "features.profiles",
                    ]
                    .into_iter()
                    .filter(|key| {
                        config.and_then(|value| value.get(*key)).and_then(Value::as_str)
                            == Some("false")
                    })
                    .collect();
                    if disabled_features.is_empty() {
                        lines.push("OK   Project media and profile features are enabled".to_string());
                    } else {
                        let settings = disabled_features
                            .iter()
                            .map(|key| format!("{key}=true"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        lines.push(format!("FAIL project features must not be disabled ({}); run `incus project set claude-sandbox {settings}`", disabled_features.join(", ")));
                    }

                    let missing_limits: Vec<&str> = [
                        "limits.virtual-machines",
                        "limits.cpu",
                        "limits.memory",
                        "limits.disk",
                    ]
                    .into_iter()
                    .filter(|key| {
                        config
                            .and_then(|value| value.get(*key))
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty)
                    })
                    .collect();
                    if missing_limits.is_empty() {
                        lines.push("OK   Project VM, CPU, memory, and disk limits are set".to_string());
                    } else {
                        let settings = missing_limits
                            .iter()
                            .map(|key| match *key {
                                "limits.virtual-machines" | "limits.cpu" => format!("{key}=<n>"),
                                _ => format!("{key}=<size>"),
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        lines.push(format!("FAIL project resource limits are missing or empty ({}); run `incus project set claude-sandbox {settings}`", missing_limits.join(", ")));
                    }
                }
                Err(error) => lines.push(format!("FAIL project claude-sandbox is not readable: {}; create it with `incus project create claude-sandbox -c restricted=true -c limits.containers=0 -c limits.virtual-machines=<n> -c limits.cpu=<n> -c limits.memory=<size> -c limits.disk=<size>` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)", one_line(&error))),
            }

            match self.default_profile() {
                Ok((_, _, has_nic)) => {
                    lines.push("OK   Project default profile has a root disk with a storage pool".to_string());
                    if has_nic {
                        lines.push("OK   Project default profile has a NIC".to_string());
                    } else {
                        lines.push("WARN Project default profile has no NIC; add one with `incus profile device add default eth0 nic network=incusbr0 name=eth0 --project claude-sandbox` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
                    }
                }
                Err(error) => lines.push(format!("FAIL project default profile has no usable root disk: {}; run `incus profile device add default root disk path=/ pool=default --project claude-sandbox` (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)", one_line(&error))),
            }
        } else {
            lines.push("FAIL cannot check server trust until the client and remote are configured (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
            lines.push("FAIL cannot check certificate confinement until the client and remote are configured (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
            lines.push("FAIL cannot check project restrictions until the client and remote are configured (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
            lines.push("FAIL cannot check project media and profile features until the client and remote are configured (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
            lines.push("FAIL cannot check project resource limits until the client and remote are configured (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
            lines.push("FAIL cannot check the project default profile until the client and remote are configured (see https://nsg.github.io/claude-sandbox/vm.html#one-time-host-setup)".to_string());
        }
        let report = format!("Virtual Machine Bridge preflight:\n{}\n", lines.join("\n"));
        self.healthy
            .store(preflight_is_healthy(&report), Ordering::Release);
        report
    }

    fn default_profile(&self) -> Result<(String, String, bool), String> {
        let profile = self.query(
            "/1.0/profiles/default?project=claude-sandbox",
            Duration::from_secs(10),
        )?;
        let devices = profile
            .get("devices")
            .and_then(Value::as_object)
            .ok_or_else(|| "profile response has no devices".to_string())?;
        let (root_name, root_device) = devices
            .iter()
            .find(|(_, device)| {
                device.get("type").and_then(Value::as_str) == Some("disk")
                    && device.get("path").and_then(Value::as_str) == Some("/")
            })
            .ok_or_else(|| "profile has no root disk device".to_string())?;
        let pool = root_device
            .get("pool")
            .and_then(Value::as_str)
            .filter(|pool| !pool.is_empty())
            .ok_or_else(|| "root disk device has no pool".to_string())?;
        let has_nic = devices
            .values()
            .any(|device| device.get("type").and_then(Value::as_str) == Some("nic"));
        Ok((pool.to_string(), root_name.to_string(), has_nic))
    }

    fn ensure_healthy(&self) -> Result<(), Response> {
        if self.healthy.load(Ordering::Acquire) {
            return Ok(());
        }
        let report = self.checked_report();
        if preflight_is_healthy(&report) {
            Ok(())
        } else {
            Err(Response::error(report.trim_end()))
        }
    }

    // Leftover VMs from an earlier session are removed once, the first time the
    // setup is seen healthy; a later outage must not wipe this session's VMs.
    fn checked_report(&self) -> String {
        let report = self.preflight_report();
        if preflight_is_healthy(&report) && !self.cleaned.swap(true, Ordering::AcqRel) {
            self.cleanup_instances(false);
        }
        report
    }

    fn handle(&self, request: Request) -> Response {
        if self.shutting_down.load(Ordering::Acquire) {
            return Response::error("bridge is shutting down");
        }
        let parsed = match parse_args(&request.args) {
            Ok(command) => command,
            Err(error) => return Response::error(error),
        };
        if parsed == VmCommand::Help {
            return Response::ok(HELP);
        }
        if parsed == VmCommand::Status {
            let report = self.checked_report();
            return Response {
                exit_code: if preflight_is_healthy(&report) { 0 } else { 1 },
                stdout: report,
                stderr: String::new(),
            };
        }
        if let Err(response) = self.ensure_healthy() {
            return response;
        }
        let _use = match parsed.used_vm().map(|name| self.begin_use(name)) {
            Some(Err(response)) => return response,
            Some(Ok(guard)) => Some(guard),
            None => None,
        };
        if let VmCommand::Delete { name } = &parsed {
            self.touched
                .lock()
                .expect("touch lock poisoned")
                .remove(name);
        }

        match parsed {
            VmCommand::List { json } => self.list(json),
            VmCommand::Info { name, json } => self.info(&name, json),
            VmCommand::Launch(options) => self.launch(&options),
            VmCommand::Start { name } => self.instance_action("start", &name, false),
            VmCommand::Stop { name, force } => self.instance_action("stop", &name, force),
            VmCommand::Restart { name, force } => self.instance_action("restart", &name, force),
            VmCommand::Delete { name } => self.instance_action("delete", &name, true),
            VmCommand::Eject { name } => self.eject(&name),
            VmCommand::Screen { name } => self.screen(&name),
            VmCommand::Exec {
                name,
                timeout,
                command,
            } => self.exec(&name, timeout, &command),
            VmCommand::Pipe { .. } => {
                Response::error("pipe needs a streaming connection; run it with the vm command")
            }
            VmCommand::ConsoleLog { name } => self.console_log(&name),
            VmCommand::Import { path, name } => self.import(&path, &name, request.cwd.as_deref()),
            VmCommand::Media { json } => self.media(json),
            VmCommand::MediaDelete { name } => self.media_delete(&name),
            VmCommand::Help | VmCommand::Status => unreachable!(),
        }
    }

    fn list(&self, as_json: bool) -> Response {
        let instances = match self.query(
            "/1.0/instances?recursion=2&project=claude-sandbox",
            DEFAULT_TIMEOUT,
        ) {
            Ok(value) => summarize_instances(&value),
            Err(error) => return Response::error(error),
        };
        if as_json {
            return json_response(&instances);
        }
        let mut output = String::new();
        for item in instances.as_array().into_iter().flatten() {
            output.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                string_field(item, "name"),
                string_field(item, "status"),
                string_array(item, "ipv4").join(","),
                string_array(item, "ipv6").join(","),
                string_field(item, "cpus"),
                string_field(item, "memory"),
                lifetime(item)
            ));
        }
        Response::ok(output)
    }

    fn portal_instances(&self) -> Result<Value, String> {
        let instances = self.query(
            "/1.0/instances?recursion=2&project=claude-sandbox",
            Duration::from_secs(10),
        )?;
        Ok(Value::Array(
            instances
                .as_array()
                .into_iter()
                .flatten()
                .map(portal_instance)
                .collect(),
        ))
    }

    fn info(&self, name: &str, as_json: bool) -> Response {
        let instances = match self.query(
            "/1.0/instances?recursion=2&project=claude-sandbox",
            DEFAULT_TIMEOUT,
        ) {
            Ok(value) => value,
            Err(error) => return Response::error(error),
        };
        let Some(instance) = instances
            .as_array()
            .into_iter()
            .flatten()
            .find(|instance| instance.get("name").and_then(Value::as_str) == Some(name))
            .map(summarize_instance)
        else {
            return Response::error(format!("instance '{name}' does not exist"));
        };
        if as_json {
            return json_response(&instance);
        }
        Response::ok(format!(
            "name: {}\nstatus: {}\nipv4: {}\nipv6: {}\ncpus: {}\nmemory: {}\nlifetime: {}\n{}",
            string_field(&instance, "name"),
            string_field(&instance, "status"),
            string_array(&instance, "ipv4").join(", "),
            string_array(&instance, "ipv6").join(", "),
            string_field(&instance, "cpus"),
            string_field(&instance, "memory"),
            lifetime(&instance),
            idle_report(&instance)
        ))
    }

    fn launch(&self, options: &LaunchOptions) -> Response {
        // The failure paths below force-delete NAME, so it must not already
        // exist and no concurrent launch may create it.
        if !self
            .launching
            .lock()
            .expect("launch lock poisoned")
            .insert(options.name.clone())
        {
            return Response::error(format!("'{}' is already being launched", options.name));
        }
        let _claim = LaunchClaim {
            names: Arc::clone(&self.launching),
            name: options.name.clone(),
        };
        match self.instances() {
            Ok(instances) if instances.iter().any(|(name, _)| *name == options.name) => {
                return Response::error(format!("instance '{}' already exists", options.name));
            }
            Ok(_) => {}
            Err(error) => return Response::error(error),
        }
        self.stop_relay(&options.name);
        let wanted = match &options.source {
            LaunchSource::PublicImage(_) => None,
            LaunchSource::LocalImage(name) => Some((name, "qcow2", "--image")),
            LaunchSource::Iso(name) => Some((name, "iso", "--iso")),
        };
        if let Some((name, kind, flag)) = wanted {
            let media = match self.media_value() {
                Ok(media) => media,
                Err(error) => return Response::error(error),
            };
            let found = media.as_array().into_iter().flatten().any(|entry| {
                string_field(entry, "name") == name && string_field(entry, "type") == kind
            });
            if !found {
                return Response::error(format!(
                    "{flag} '{name}' is not an imported {kind} (see `vm media`; import with `vm import PATH NAME`)"
                ));
            }
        }
        let (pool, root_device, _) = match self.default_profile() {
            Ok(profile) => profile,
            Err(error) => return Response::error(error),
        };
        let (args, body) = build_launch(
            options,
            &pool,
            &root_device,
            self.remote,
            self.project,
            unix_now(),
        );
        let output = match self.run_command(
            &args,
            CommandInput::Bytes(body.into_bytes()),
            LONG_LAUNCH_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        ) {
            Ok(output) => output,
            Err(error) => {
                self.force_delete(&options.name);
                return Response::error(format!("{error}; deleted any half-created VM"));
            }
        };
        if output.timed_out {
            self.force_delete(&options.name);
            return Response::error(
                "Incus create timed out after 1800s; deleted any half-created VM",
            );
        }
        if !output.status.success() {
            self.force_delete(&options.name);
            let mut response = command_response(output);
            response
                .stderr
                .push_str("vm: deleted any half-created VM\n");
            push_tpm_hint(&mut response, options);
            return response;
        }
        let start_args = vec![
            "start".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{}", self.remote, options.name),
        ];
        match self.run_command(
            &start_args,
            CommandInput::Null,
            LONG_LAUNCH_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        ) {
            Ok(output) if output.status.success() && !output.timed_out => {
                Response::ok(format!("started {}\n", options.name))
            }
            Ok(output) => {
                self.force_delete(&options.name);
                if output.timed_out {
                    Response::error(
                        "Incus start timed out after 1800s; deleted the half-created VM",
                    )
                } else {
                    let mut response = command_response(output);
                    response
                        .stderr
                        .push_str("vm: deleted the half-created VM\n");
                    push_tpm_hint(&mut response, options);
                    response
                }
            }
            Err(error) => {
                self.force_delete(&options.name);
                Response::error(format!("{error}; deleted the half-created VM"))
            }
        }
    }

    fn instance_action(&self, verb: &str, name: &str, force: bool) -> Response {
        if matches!(verb, "start" | "stop" | "delete") {
            self.stop_relay(name);
        }
        let mut args = vec![
            verb.to_string(),
            "--project".to_string(),
            self.project.to_string(),
        ];
        if force {
            args.push("--force".to_string());
        }
        args.push(format!("{}:{name}", self.remote));
        match self.run_command(
            &args,
            CommandInput::Null,
            DEFAULT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        ) {
            Ok(output) if output.timed_out => {
                if verb == "stop" && !force {
                    Response::error(format!(
                        "guest did not respond to the shutdown request within {}s; retry with `vm stop {name} --force`",
                        DEFAULT_TIMEOUT.as_secs()
                    ))
                } else {
                    Response::error(format!(
                        "Incus {verb} timed out after {}s",
                        DEFAULT_TIMEOUT.as_secs()
                    ))
                }
            }
            Ok(output) => command_response(output),
            Err(error) => Response::error(error),
        }
    }

    fn eject(&self, name: &str) -> Response {
        let args = vec![
            "config".to_string(),
            "device".to_string(),
            "remove".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{name}", self.remote),
            "iso".to_string(),
        ];
        match self.run_command(
            &args,
            CommandInput::Null,
            DEFAULT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        ) {
            Ok(output) if output.timed_out => Response::error(format!(
                "Incus eject timed out after {}s",
                DEFAULT_TIMEOUT.as_secs()
            )),
            Ok(output) if output.status.success() => {
                Response::ok(format!("ejected the ISO from {name}\n"))
            }
            Ok(output)
                if String::from_utf8_lossy(&output.stderr).contains("Device doesn't exist") =>
            {
                Response::error(format!("{name} has no ISO attached"))
            }
            Ok(output) => command_response(output),
            Err(error) => Response::error(error),
        }
    }

    fn exec(&self, name: &str, timeout: Duration, guest_command: &[String]) -> Response {
        let mut args = vec![
            "exec".to_string(),
            "-T".to_string(),
            "-n".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{name}", self.remote),
            "--".to_string(),
        ];
        args.extend_from_slice(guest_command);
        match self.run_command(&args, CommandInput::Null, timeout, EXEC_OUTPUT_LIMIT) {
            Ok(mut output) if output.timed_out => {
                append_notice_capped(
                    &mut output.stderr,
                    EXEC_OUTPUT_LIMIT,
                    &format!("vm: exec timed out after {}s\n", timeout.as_secs()),
                );
                Response {
                    exit_code: 124,
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                }
            }
            Ok(output) => command_response(output),
            Err(error) => Response::error(error),
        }
    }

    /// Serves one `vm pipe` connection: frames from the client feed the guest
    /// command's stdin, its stdout and stderr go back as frames, and the last
    /// frame carries its exit code. Returns that code for the log.
    fn handle_pipe(
        &self,
        args: &[String],
        reader: BufReader<&UnixStream>,
        stream: &UnixStream,
        request_slot: RequestSlot,
    ) -> i32 {
        let response = match self.prepare_pipe(args, request_slot) {
            Ok(start) => return self.run_pipe(start, reader, stream),
            Err(response) => response,
        };
        let mut writer = stream;
        let _ = write_response_frames(&mut writer, &response);
        response.exit_code
    }

    fn prepare_pipe(
        &self,
        args: &[String],
        request_slot: RequestSlot,
    ) -> Result<PipeStart, Response> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(Response::error("bridge is shutting down"));
        }
        let (name, command) = match parse_args(args).map_err(Response::error)? {
            VmCommand::Pipe { name, command } => (name, command),
            _ => return Err(Response::error("not a pipe request")),
        };
        self.ensure_healthy()?;
        if !reserve_connection(&self.pipes, self.max_pipes) {
            return Err(Response::error(format!(
                "{} pipes are already open; close one and retry",
                self.max_pipes
            )));
        }
        let pipe_slot = RequestSlot(Arc::clone(&self.pipes));
        // A pipe can stay open for hours, so it must not hold one of the
        // short-request slots that every other command shares.
        drop(request_slot);
        let vm_use = self.begin_use(&name)?;
        Ok(PipeStart {
            name,
            command,
            _use: vm_use,
            _slot: pipe_slot,
        })
    }

    fn run_pipe(
        &self,
        start: PipeStart,
        mut reader: BufReader<&UnixStream>,
        stream: &UnixStream,
    ) -> i32 {
        let mut writer = stream;
        let fail = |writer: &mut &UnixStream, message: String| {
            let response = Response::error(message);
            let _ = write_response_frames(writer, &response);
            response.exit_code
        };
        if stream.set_read_timeout(None).is_err() || stream.set_write_timeout(None).is_err() {
            return fail(
                &mut writer,
                "could not prepare the pipe connection".to_string(),
            );
        }
        let mut args = vec![
            "exec".to_string(),
            "-T".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{}", self.remote, start.name),
            "--".to_string(),
        ];
        args.extend_from_slice(&start.command);
        let mut command = match self.command() {
            Ok(command) => command,
            Err(error) => return fail(&mut writer, error),
        };
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return fail(
                    &mut writer,
                    format!("failed to execute Incus client: {error}"),
                );
            }
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout missing");
        let stderr = child.stderr.take().expect("piped stderr missing");
        let writer = Mutex::new(stream);
        let client_gone = AtomicBool::new(false);
        let done = AtomicBool::new(false);

        thread::scope(|scope| {
            let writer = &writer;
            let client_gone = &client_gone;
            let done = &done;
            // The client ends stdin with an EOF frame and stays connected for
            // the output; a bare end of stream means it went away.
            scope.spawn(move || {
                let mut stdin = stdin;
                loop {
                    match read_pipe_frame(&mut reader) {
                        Ok(Some((FRAME_STDIN, data))) => {
                            if let Some(pipe) = stdin.as_mut()
                                && pipe.write_all(&data).is_err()
                            {
                                stdin = None;
                            }
                        }
                        Ok(Some((FRAME_STDIN_EOF, _))) => stdin = None,
                        _ => {
                            client_gone.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
            });
            let pump = move |mut source: Box<dyn Read + Send>, kind: u8| {
                let mut buffer = vec![0; PIPE_CHUNK];
                loop {
                    match source.read(&mut buffer) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            let mut writer = writer.lock().expect("pipe writer lock poisoned");
                            if write_pipe_frame(&mut *writer, kind, &buffer[..n]).is_err() {
                                client_gone.store(true, Ordering::Release);
                                return;
                            }
                        }
                    }
                }
            };
            let stdout_pump = scope.spawn(move || pump(Box::new(stdout), FRAME_STDOUT));
            let stderr_pump = scope.spawn(move || pump(Box::new(stderr), FRAME_STDERR));
            // Writing to a closed socket fails at once, so a heartbeat notices a
            // vanished client even while the stdin writer is stuck on a guest
            // that does not read and the pumps have nothing to send.
            scope.spawn(move || {
                let mut last = Instant::now();
                while !done.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(100));
                    if last.elapsed() < PIPE_HEARTBEAT_INTERVAL {
                        continue;
                    }
                    last = Instant::now();
                    // A pump holding the lock notices a closed socket itself.
                    let Ok(mut writer) = writer.try_lock() else {
                        continue;
                    };
                    if done.load(Ordering::Acquire) {
                        return;
                    }
                    if write_pipe_frame(&mut *writer, FRAME_HEARTBEAT, &[]).is_err() {
                        client_gone.store(true, Ordering::Release);
                        return;
                    }
                }
            });

            let mut status = None;
            let mut cancelled = false;
            loop {
                if !cancelled
                    && (client_gone.load(Ordering::Acquire)
                        || self.shutting_down.load(Ordering::Acquire))
                {
                    cancelled = true;
                    let _ = child.kill();
                    // Wakes every thread blocked on the socket, so none of them
                    // waits on a client that is gone or no longer reading.
                    let _ = stream.shutdown(Shutdown::Both);
                }
                if status.is_none() {
                    match child.try_wait() {
                        Ok(Some(exit)) => status = Some(Some(exit)),
                        Ok(None) => {}
                        Err(_) => {
                            let _ = child.kill();
                            status = Some(child.wait().ok());
                        }
                    }
                }
                if status.is_some() && stdout_pump.is_finished() && stderr_pump.is_finished() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            done.store(true, Ordering::Release);
            let code = match status.flatten() {
                Some(status) => status
                    .code()
                    .or_else(|| status.signal().map(|signal| 128 + signal))
                    .unwrap_or(1),
                None => 1,
            };
            if !client_gone.load(Ordering::Acquire) && !cancelled {
                let mut writer = writer.lock().expect("pipe writer lock poisoned");
                let _ = write_pipe_frame(&mut *writer, FRAME_EXIT, &code.to_be_bytes());
            }
            let _ = stream.shutdown(Shutdown::Both);
            code
        })
    }

    fn console_log(&self, name: &str) -> Response {
        let args = vec![
            "console".to_string(),
            "--show-log".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{name}", self.remote),
        ];
        match self.run_command(
            &args,
            CommandInput::Null,
            DEFAULT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        ) {
            Ok(output) => {
                let message = b"Instance is not container type";
                let too_old = output
                    .stderr
                    .windows(message.len())
                    .any(|window| window == message)
                    || output
                        .stdout
                        .windows(message.len())
                        .any(|window| window == message);
                let mut response = command_response(output);
                if too_old {
                    response.stderr.push_str(
                        "vm: the host's Incus server is too old for VM console logs; use a version newer than 6.0.0\n",
                    );
                }
                response
            }
            Err(error) => Response::error(error),
        }
    }

    fn import(&self, path: &str, name: &str, cwd: Option<&str>) -> Response {
        let source = match self.open_workspace_file(path, cwd) {
            Ok(file) => file,
            Err(error) => return Response::error(error),
        };
        self.import_opened(source, name)
    }

    fn import_opened(&self, mut source: File, name: &str) -> Response {
        let _import = self.import_lock.lock().expect("import lock poisoned");
        let source_size = match source.metadata() {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                return Response::error(format!("could not inspect import size: {error}"));
            }
        };
        if source_size > self.max_import_size {
            return Response::error(format!(
                "import exceeds the {} byte maximum",
                self.max_import_size
            ));
        }
        match self.media_names() {
            Ok(names) if names.iter().any(|existing| existing == name) => {
                return Response::error(format!("media name '{name}' already exists"));
            }
            Ok(names) if names.len() >= self.max_media => {
                return Response::error(format!(
                    "retained media limit ({}) reached; run `vm media-delete NAME` before importing another image",
                    self.max_media
                ));
            }
            Err(error) => return Response::error(error),
            _ => {}
        }
        let (mut file, _snapshot, snapshot_size) = match self.snapshot_file(&mut source) {
            Ok(snapshot) => snapshot,
            Err(error) => return Response::error(error),
        };
        let kind = match inspect_media(&mut file) {
            Ok(kind) => kind,
            Err(error) => return Response::error(error),
        };
        let type_cap = match kind {
            MediaKind::Iso => self.max_iso_size,
            MediaKind::Qcow2 => self.max_import_size,
        };
        if snapshot_size > type_cap {
            return Response::error(format!(
                "{} import exceeds the {} byte maximum",
                match kind {
                    MediaKind::Iso => "ISO",
                    MediaKind::Qcow2 => "qcow2",
                },
                type_cap
            ));
        }
        if let Err(error) = file.seek(SeekFrom::Start(0)) {
            return Response::error(format!("could not rewind import file: {error}"));
        }

        match kind {
            MediaKind::Iso => {
                let (pool, _, _) = match self.default_profile() {
                    Ok(profile) => profile,
                    Err(error) => return Response::error(error),
                };
                let args = vec![
                    "storage".to_string(),
                    "volume".to_string(),
                    "import".to_string(),
                    "--type=iso".to_string(),
                    "--project".to_string(),
                    self.project.to_string(),
                    format!("{}:{pool}", self.remote),
                    "/dev/stdin".to_string(),
                    name.to_string(),
                ];
                match self.run_command(
                    &args,
                    CommandInput::File(file),
                    IMPORT_TIMEOUT,
                    COMMAND_OUTPUT_LIMIT,
                ) {
                    Ok(output) => command_response(output),
                    Err(error) => Response::error(error),
                }
            }
            MediaKind::Qcow2 => self.import_qcow2(file, name),
        }
    }

    fn prepare_snapshot_dir(&self) -> Result<(), String> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.snapshot_dir)
            .map_err(|error| format!("could not create import snapshot directory: {error}"))?;
        fs::set_permissions(&self.snapshot_dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("could not secure import snapshot directory: {error}"))
    }

    fn cleanup_snapshots(&self) -> Result<(), String> {
        if paths_overlap(
            &canonicalize_for_comparison(&self.workspace_root),
            &canonicalize_for_comparison(&self.snapshot_dir),
        ) {
            return Err(
                "refusing to clean an import snapshot directory that overlaps the workspace"
                    .to_string(),
            );
        }
        self.prepare_snapshot_dir()?;
        let entries = fs::read_dir(&self.snapshot_dir)
            .map_err(|error| format!("could not scan import snapshot directory: {error}"))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("could not read import snapshot entry: {error}"))?;
            let file_type = entry
                .file_type()
                .map_err(|error| format!("could not inspect import snapshot entry: {error}"))?;
            if file_type.is_file() || file_type.is_symlink() {
                fs::remove_file(entry.path())
                    .map_err(|error| format!("could not remove stale import snapshot: {error}"))?;
            }
        }
        Ok(())
    }

    fn snapshot_file(&self, source: &mut File) -> Result<(File, Snapshot, u64), String> {
        self.prepare_snapshot_dir()?;
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("could not rewind import file: {error}"))?;
        let mut random = [0_u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut random))
            .map_err(|error| format!("could not generate import snapshot name: {error}"))?;
        let random = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = self
            .snapshot_dir
            .join(format!("import-{}-{random}", process::id()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("could not create import snapshot: {error}"))?;
        let snapshot = Snapshot { path: path.clone() };
        let copied = std::io::copy(
            &mut source.take(self.max_import_size.saturating_add(1)),
            &mut output,
        )
        .map_err(|error| format!("could not copy import snapshot: {error}"))?;
        if copied > self.max_import_size {
            return Err(format!(
                "import exceeds the {} byte maximum",
                self.max_import_size
            ));
        }
        output
            .flush()
            .map_err(|error| format!("could not finish import snapshot: {error}"))?;
        drop(output);
        let file = File::open(&path)
            .map_err(|error| format!("could not reopen import snapshot: {error}"))?;
        Ok((file, snapshot, copied))
    }

    fn import_qcow2(&self, file: File, name: &str) -> Response {
        let metadata_path = match make_metadata_tarball(&self.runtime_dir) {
            Ok(path) => path,
            Err(error) => return Response::error(error),
        };
        let args = vec![
            "image".to_string(),
            "import".to_string(),
            "--alias".to_string(),
            name.to_string(),
            "--project".to_string(),
            self.project.to_string(),
            metadata_path.to_string_lossy().into_owned(),
            "/dev/stdin".to_string(),
            format!("{}:", self.remote),
        ];
        let result = self.run_command(
            &args,
            CommandInput::File(file),
            IMPORT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        );
        let _ = fs::remove_file(&metadata_path);
        match result {
            Ok(output) => command_response(output),
            Err(error) => Response::error(error),
        }
    }

    fn open_workspace_file(&self, requested: &str, cwd: Option<&str>) -> Result<File, String> {
        let requested = Path::new(requested);
        let host_path = if requested.is_absolute() {
            let relative = clean_container_relative(requested)?;
            self.workspace_root.join(relative)
        } else {
            let cwd =
                cwd.ok_or_else(|| "request did not include a working directory".to_string())?;
            let cwd_relative = clean_container_relative(Path::new(cwd))?;
            let relative = clean_relative(requested)?;
            self.workspace_root.join(cwd_relative).join(relative)
        };
        let error = || {
            format!(
                "cannot import {}: not a regular file inside the workspace",
                requested.display()
            )
        };
        let canonical = fs::canonicalize(&host_path).map_err(|_| error())?;
        if !canonical.starts_with(&self.workspace_root) {
            return Err(error());
        }
        let Some(file) = open_untrusted_path(&host_path) else {
            return Err(error());
        };
        let metadata = file.metadata().map_err(|_| error())?;
        if !metadata.is_file() {
            return Err(error());
        }
        let resolved = fs::canonicalize(proc_fd_path(&file)).map_err(|_| error())?;
        if !resolved.starts_with(&self.workspace_root) {
            return Err(error());
        }
        Ok(file)
    }

    fn media_value(&self) -> Result<Value, String> {
        let (pool, _, _) = self.default_profile()?;
        let volumes = self.query(
            &format!("/1.0/storage-pools/{pool}/volumes/custom?recursion=1&project=claude-sandbox"),
            DEFAULT_TIMEOUT,
        )?;
        let images = self.query(
            "/1.0/images?recursion=1&project=claude-sandbox",
            DEFAULT_TIMEOUT,
        )?;
        let mut media = Vec::new();
        for volume in volumes.as_array().into_iter().flatten() {
            if volume.get("content_type").and_then(Value::as_str) == Some("iso")
                && let Some(name) = volume.get("name").and_then(Value::as_str)
            {
                media.push(json!({"name": name, "type": "iso"}));
            }
        }
        for image in images.as_array().into_iter().flatten() {
            for alias in image
                .get("aliases")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = alias.get("name").and_then(Value::as_str) {
                    media.push(json!({"name": name, "type": "qcow2"}));
                }
            }
        }
        media.sort_by(|left, right| string_field(left, "name").cmp(string_field(right, "name")));
        Ok(Value::Array(media))
    }

    fn media_names(&self) -> Result<Vec<String>, String> {
        Ok(self
            .media_value()?
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect())
    }

    fn media(&self, as_json: bool) -> Response {
        let media = match self.media_value() {
            Ok(media) => media,
            Err(error) => return Response::error(error),
        };
        if as_json {
            return json_response(&media);
        }
        let mut output = String::new();
        for entry in media.as_array().into_iter().flatten() {
            output.push_str(&format!(
                "{}\t{}\n",
                string_field(entry, "name"),
                string_field(entry, "type")
            ));
        }
        Response::ok(output)
    }

    fn media_delete(&self, name: &str) -> Response {
        let media = match self.media_value() {
            Ok(media) => media,
            Err(error) => return Response::error(error),
        };
        let Some(kind) = media.as_array().into_iter().flatten().find_map(|entry| {
            (entry.get("name").and_then(Value::as_str) == Some(name))
                .then(|| string_field(entry, "type").to_string())
        }) else {
            return Response::error(format!("media '{name}' does not exist"));
        };
        let args = if kind == "iso" {
            let (pool, _, _) = match self.default_profile() {
                Ok(profile) => profile,
                Err(error) => return Response::error(error),
            };
            vec![
                "storage".to_string(),
                "volume".to_string(),
                "delete".to_string(),
                "--project".to_string(),
                self.project.to_string(),
                format!("{}:{pool}", self.remote),
                name.to_string(),
            ]
        } else {
            vec![
                "image".to_string(),
                "delete".to_string(),
                "--project".to_string(),
                self.project.to_string(),
                format!("{}:{name}", self.remote),
            ]
        };
        match self.run_command(
            &args,
            CommandInput::Null,
            DEFAULT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        ) {
            Ok(output) => command_response(output),
            Err(error) => Response::error(error),
        }
    }

    fn screen(&self, name: &str) -> Response {
        let _starting = self.relay_start.lock().expect("relay start lock poisoned");
        if let Some(relay) = self.relays.lock().expect("relay lock poisoned").get(name)
            && relay.session.is_open()
            && relay.socket_path.exists()
        {
            return Response::ok(format!(
                "spice+unix:///run/claude-sandbox/vm-{name}.spice\n"
            ));
        }
        self.stop_relay(name);
        match self.start_relay(name) {
            Ok(()) => Response::ok(format!(
                "spice+unix:///run/claude-sandbox/vm-{name}.spice\n"
            )),
            Err(error) => Response::error(error),
        }
    }

    fn start_relay(&self, name: &str) -> Result<(), String> {
        let public_path = self.runtime_dir.join(format!("vm-{name}.spice"));
        let _ = fs::remove_file(&public_path);
        let session = Arc::new(ConsoleSession::start(
            &self.conf_dir,
            self.remote,
            self.project,
            name,
            SCREEN_START_TIMEOUT,
        )?);
        let listener = match UnixListener::bind(&public_path) {
            Ok(listener) => listener,
            Err(error) => {
                session.close();
                return Err(format!("could not bind SPICE relay: {error}"));
            }
        };
        if let Err(error) = fs::set_permissions(&public_path, fs::Permissions::from_mode(0o600)) {
            session.close();
            let _ = fs::remove_file(&public_path);
            return Err(format!("could not secure SPICE relay: {error}"));
        }
        if let Err(error) = listener.set_nonblocking(true) {
            session.close();
            let _ = fs::remove_file(&public_path);
            return Err(format!("could not configure SPICE relay: {error}"));
        }
        let connections = Arc::new(Mutex::new(HashMap::new()));
        let connection_count = Arc::new(AtomicUsize::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let relay = Relay {
            session: Arc::clone(&session),
            socket_path: public_path.clone(),
            connections: Arc::clone(&connections),
            stopping: Arc::clone(&stopping),
        };
        self.relays
            .lock()
            .expect("relay lock poisoned")
            .insert(name.to_string(), relay);
        let relays = Arc::clone(&self.relays);
        let uses = Arc::clone(&self.uses);
        let relay_name = name.to_string();
        let max_connections = self.max_relay_connections;
        let idle_timeout = self.relay_idle_timeout;
        thread::spawn(move || {
            let started = Instant::now();
            let connection_ids = AtomicU64::new(0);
            let mut had_connection = false;
            loop {
                match listener.accept() {
                    Ok((client, _)) => {
                        if !reserve_connection(&connection_count, max_connections) {
                            let _ = client.shutdown(Shutdown::Both);
                            continue;
                        }
                        let Ok(client_clone) = client.try_clone() else {
                            let _ = client.shutdown(Shutdown::Both);
                            connection_count.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        };
                        let id = connection_ids.fetch_add(1, Ordering::Relaxed);
                        {
                            // Same lock order as `claim_idle`: no viewer joins a VM
                            // the idle reaper has claimed.
                            let uses = uses.lock().expect("use lock poisoned");
                            let mut active =
                                connections.lock().expect("relay connection lock poisoned");
                            if stopping.load(Ordering::Acquire)
                                || uses.reaping.contains(&relay_name)
                            {
                                let _ = client.shutdown(Shutdown::Both);
                                connection_count.fetch_sub(1, Ordering::AcqRel);
                                continue;
                            }
                            active.insert(
                                id,
                                RelayConnection {
                                    client: client_clone,
                                    upstream: None,
                                },
                            );
                        }
                        had_connection = true;
                        let session = Arc::clone(&session);
                        let connections = Arc::clone(&connections);
                        let connection_count = Arc::clone(&connection_count);
                        let stopping = Arc::clone(&stopping);
                        thread::spawn(move || {
                            if stopping.load(Ordering::Acquire) {
                                connections
                                    .lock()
                                    .expect("relay connection lock poisoned")
                                    .remove(&id);
                                connection_count.fetch_sub(1, Ordering::AcqRel);
                                return;
                            }
                            // SPICE opens one connection per channel; each gets its own
                            // data WebSocket on the shared console operation.
                            let Ok((reader, upstream)) = session.connect() else {
                                let _ = client.shutdown(Shutdown::Both);
                                connections
                                    .lock()
                                    .expect("relay connection lock poisoned")
                                    .remove(&id);
                                connection_count.fetch_sub(1, Ordering::AcqRel);
                                return;
                            };
                            {
                                let mut active =
                                    connections.lock().expect("relay connection lock poisoned");
                                if stopping.load(Ordering::Acquire) {
                                    let _ = client.shutdown(Shutdown::Both);
                                    upstream.shutdown();
                                    active.remove(&id);
                                    connection_count.fetch_sub(1, Ordering::AcqRel);
                                    return;
                                }
                                if let Some(connection) = active.get_mut(&id) {
                                    connection.upstream = Some(Arc::clone(&upstream));
                                }
                            }
                            incus_console::relay(client, reader, upstream);
                            connections
                                .lock()
                                .expect("relay connection lock poisoned")
                                .remove(&id);
                            connection_count.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
                // Like `incus console`, the relay ends once its viewer has
                // disconnected every channel, or if nobody connects in time.
                let idle = connection_count.load(Ordering::Acquire) == 0
                    && (had_connection || started.elapsed() >= idle_timeout);
                if !session.is_open() || idle {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            stopping.store(true, Ordering::Release);
            shutdown_connections(&connections);
            session.close();
            let mut map = relays.lock().expect("relay lock poisoned");
            if map
                .get(&relay_name)
                .is_some_and(|relay| Arc::ptr_eq(&relay.session, &session))
            {
                map.remove(&relay_name);
                let _ = fs::remove_file(&public_path);
            }
        });
        Ok(())
    }

    fn stop_relay(&self, name: &str) {
        let relay = self
            .relays
            .lock()
            .expect("relay lock poisoned")
            .remove(name);
        if let Some(relay) = relay {
            relay.stopping.store(true, Ordering::Release);
            shutdown_connections(&relay.connections);
            relay.session.close();
            let _ = fs::remove_file(relay.socket_path);
        }
    }

    fn stop_all_relays(&self) {
        let names: Vec<String> = self
            .relays
            .lock()
            .expect("relay lock poisoned")
            .keys()
            .cloned()
            .collect();
        for name in names {
            self.stop_relay(&name);
        }
    }

    fn force_delete(&self, name: &str) {
        self.stop_relay(name);
        let args = vec![
            "delete".to_string(),
            "--force".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{name}", self.remote),
        ];
        let _ = self.run_command(
            &args,
            CommandInput::Null,
            DEFAULT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        );
    }

    fn begin_use(&self, name: &str) -> Result<VmUse, Response> {
        {
            let mut uses = self.uses.lock().expect("use lock poisoned");
            if uses.reaping.contains(name) {
                return Err(Response::error(format!(
                    "{name} sat idle past its limit and is being stopped or deleted; check `vm list`"
                )));
            }
            *uses.active.entry(name.to_string()).or_default() += 1;
        }
        self.touch(name);
        Ok(VmUse {
            bridge: self.clone(),
            name: name.to_string(),
        })
    }

    /// Reserves NAME for an idle stop, unless a command, launch or open
    /// display is using it. New commands are refused until the claim drops.
    fn claim_idle(&self, name: &str) -> Option<ReapClaim> {
        let mut uses = self.uses.lock().expect("use lock poisoned");
        let busy = uses.active.contains_key(name)
            || self
                .launching
                .lock()
                .expect("launch lock poisoned")
                .contains(name)
            || self
                .relays
                .lock()
                .expect("relay lock poisoned")
                .get(name)
                .is_some_and(|relay| {
                    !relay
                        .connections
                        .lock()
                        .expect("relay connections lock poisoned")
                        .is_empty()
                });
        if busy || !uses.reaping.insert(name.to_string()) {
            return None;
        }
        Some(ReapClaim {
            bridge: self.clone(),
            name: name.to_string(),
        })
    }

    /// Records use in the VM's Incus config, at most once per TOUCH_INTERVAL.
    fn touch(&self, name: &str) {
        if self
            .touched
            .lock()
            .expect("touch lock poisoned")
            .get(name)
            .is_some_and(|last| last.elapsed() < TOUCH_INTERVAL)
        {
            return;
        }
        if self.write_last_used(name, unix_now()) {
            self.touched
                .lock()
                .expect("touch lock poisoned")
                .insert(name.to_string(), Instant::now());
        }
    }

    fn write_last_used(&self, name: &str, now: u64) -> bool {
        let args = vec![
            "config".to_string(),
            "set".to_string(),
            "--project".to_string(),
            self.project.to_string(),
            format!("{}:{name}", self.remote),
            format!("{LAST_USED_KEY}={now}"),
        ];
        self.run_command(
            &args,
            CommandInput::Null,
            DEFAULT_TIMEOUT,
            COMMAND_OUTPUT_LIMIT,
        )
        .is_ok_and(|output| output.status.success() && !output.timed_out)
    }

    /// Stops or deletes VMs that have been idle too long. Every input lives in
    /// Incus, so a restarted bridge picks up where the last one left off.
    fn reap(&self, now: u64) -> Vec<String> {
        let Ok(instances) = self.query(
            "/1.0/instances?recursion=1&project=claude-sandbox",
            Duration::from_secs(30),
        ) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        for instance in instances.as_array().into_iter().flatten() {
            let Some(name) = instance
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| valid_name(name))
            else {
                continue;
            };
            if last_used(instance).is_none() {
                // Adopt VMs from before idle tracking with a fresh clock.
                self.write_last_used(name, now);
                continue;
            }
            if reap_action(instance, now).is_none() {
                continue;
            }
            let Some(_claim) = self.claim_idle(name) else {
                // In use right now, e.g. an open display: that counts as use.
                self.touch(name);
                continue;
            };
            // Re-read under the claim: a command that finished since the list
            // query has already written its use.
            let Ok(current) = self.query(
                &format!("/1.0/instances/{name}?project=claude-sandbox"),
                Duration::from_secs(30),
            ) else {
                continue;
            };
            let Some(action) = reap_action(&current, now) else {
                continue;
            };
            let idle = format_duration(now.saturating_sub(last_used(&current).unwrap_or(now)));
            match action {
                Reap::Stop => {
                    self.stop_relay(name);
                    self.shut_down(name);
                    events.push(format!("stopped persistent VM {name} after {idle} idle"));
                }
                Reap::Delete => {
                    self.force_delete(name);
                    self.touched
                        .lock()
                        .expect("touch lock poisoned")
                        .remove(name);
                    events.push(format!("deleted VM {name} after {idle} idle"));
                }
            }
        }
        events
    }

    /// Every project instance's name and whether it was launched `--persistent`.
    fn instances(&self) -> Result<Vec<(String, bool)>, String> {
        let instances = self.query(
            "/1.0/instances?recursion=1&project=claude-sandbox",
            Duration::from_secs(30),
        )?;
        Ok(instances
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|instance| {
                let name = instance.get("name").and_then(Value::as_str)?;
                Some((name.to_string(), is_persistent(instance)))
            })
            .collect())
    }

    /// Deletes ephemeral VMs. With `stop_persistent`, persistent VMs are shut
    /// down, gracefully first, and kept; otherwise they are left as they are.
    fn cleanup_instances(&self, stop_persistent: bool) {
        self.stop_all_relays();
        let Ok(instances) = self.instances() else {
            return;
        };
        let mut stops = Vec::new();
        for (name, persistent) in instances {
            if !persistent {
                self.force_delete(&name);
            } else if stop_persistent {
                let bridge = self.clone();
                stops.push(thread::spawn(move || bridge.shut_down(&name)));
            }
        }
        for stop in stops {
            let _ = stop.join();
        }
    }

    fn shut_down(&self, name: &str) {
        let target = format!("{}:{name}", self.remote);
        let graceful = vec![
            "stop".to_string(),
            "--timeout".to_string(),
            PERSISTENT_STOP_TIMEOUT.as_secs().to_string(),
            "--project".to_string(),
            self.project.to_string(),
            target.clone(),
        ];
        let stopped = self
            .run_command(
                &graceful,
                CommandInput::Null,
                PERSISTENT_STOP_TIMEOUT + Duration::from_secs(10),
                COMMAND_OUTPUT_LIMIT,
            )
            .is_ok_and(|output| output.status.success() && !output.timed_out);
        if !stopped {
            let forced = vec![
                "stop".to_string(),
                "--force".to_string(),
                "--project".to_string(),
                self.project.to_string(),
                target,
            ];
            let _ = self.run_command(
                &forced,
                CommandInput::Null,
                DEFAULT_TIMEOUT,
                COMMAND_OUTPUT_LIMIT,
            );
        }
    }
}

pub fn preflight(home: &Path, workspace_root: &Path, runtime_dir: &Path) -> String {
    IncusBridge::new(home, workspace_root, runtime_dir).preflight_report()
}

pub fn preflight_is_healthy(report: &str) -> bool {
    !report.lines().any(|line| line.starts_with("FAIL "))
}

/// Read-only resource figures for the admin portal's VM page.
pub fn portal_instances() -> Result<Value, String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"));
    IncusBridge::new(&home, Path::new("/"), Path::new("/")).portal_instances()
}

pub fn run(
    socket_path: &str,
    log_path: &Path,
    workspace_root: &Path,
    runtime_dir: &Path,
    parent_pid: u32,
) {
    let log_file = proxy_log::open(log_path).unwrap_or_else(|error| {
        eprintln!(
            "vm-proxy: failed to open log {}: {error}",
            log_path.display()
        );
        process::exit(1);
    });
    let log = Arc::new(Mutex::new(log_file));
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"));
    let bridge = Arc::new(IncusBridge::new(&home, workspace_root, runtime_dir));
    let bound = proxy_socket::bind(Path::new(socket_path)).unwrap_or_else(|error| {
        eprintln!("vm-proxy: failed to bind {socket_path}: {error}");
        process::exit(1);
    });
    let listener = bound.listener;
    let socket_identity = bound.identity;
    log_line(&log, &format!("listening on {socket_path}"));

    let watchdog_bridge = Arc::clone(&bridge);
    let watchdog_log = Arc::clone(&log);
    thread::spawn(move || {
        loop {
            let current_ppid = std::os::unix::process::parent_id();
            if current_ppid != parent_pid {
                watchdog_bridge.shutting_down.store(true, Ordering::Release);
                log_line(
                    &watchdog_log,
                    &format!("parent {parent_pid} exited (ppid now {current_ppid}), cleaning up"),
                );
                watchdog_bridge.cleanup_instances(true);
                thread::sleep(Duration::from_secs(2));
                watchdog_bridge.cleanup_instances(true);
                let _ = socket_identity.remove_if_owned();
                process::exit(0);
            }
            thread::sleep(Duration::from_secs(2));
        }
    });

    if let Err(error) = bridge.cleanup_snapshots() {
        log_line(&log, &format!("ERROR   startup snapshot cleanup: {error}"));
    }
    bridge.checked_report();

    let reaper_bridge = Arc::clone(&bridge);
    let reaper_log = Arc::clone(&log);
    thread::spawn(move || {
        loop {
            if reaper_bridge.shutting_down.load(Ordering::Acquire) {
                return;
            }
            if reaper_bridge.healthy.load(Ordering::Acquire)
                || preflight_is_healthy(&reaper_bridge.checked_report())
            {
                for event in reaper_bridge.reap(unix_now()) {
                    log_line(&reaper_log, &format!("IDLE    {event}"));
                }
            }
            thread::sleep(REAP_INTERVAL);
        }
    });

    let requests = Arc::new(AtomicUsize::new(0));
    let mut last_accept_log = None;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(error) = stream.set_read_timeout(Some(REQUEST_TIMEOUT)) {
                    log_line(&log, &format!("ERROR   request read timeout: {error}"));
                    continue;
                }
                if let Err(error) = stream.set_write_timeout(Some(REQUEST_TIMEOUT)) {
                    log_line(&log, &format!("ERROR   request write timeout: {error}"));
                    continue;
                }
                if !reserve_connection(&requests, DEFAULT_MAX_REQUESTS) {
                    let mut writer = &stream;
                    let response = Response::error("bridge is busy; retry shortly");
                    let _ = serde_json::to_writer(&mut writer, &response);
                    let _ = writer.write_all(b"\n");
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let bridge = Arc::clone(&bridge);
                let log = Arc::clone(&log);
                let requests = Arc::clone(&requests);
                thread::spawn(move || {
                    let slot = RequestSlot(requests);
                    let mut reader = BufReader::new(&stream);
                    let mut writer = &stream;
                    let mut line = String::new();
                    if let Ok(n) = (&mut reader).take(1_048_576).read_line(&mut line) {
                        if n == 0 {
                            return;
                        }
                        let request = serde_json::from_str::<Request>(&line);
                        if let Ok(request) = &request
                            && request.args.first().map(String::as_str) == Some("pipe")
                        {
                            let display = truncate_log(escape_log(&request.args.join(" ")));
                            log_line(&log, &format!("OPEN    vm {display}"));
                            let denied = parse_args(&request.args).is_err();
                            let code = bridge.handle_pipe(&request.args, reader, &stream, slot);
                            let outcome = match (denied, code) {
                                (true, _) => "DENIED ",
                                (false, 0) => "ALLOWED",
                                _ => "ERROR  ",
                            };
                            log_line(&log, &format!("{outcome} vm {display} -> {code}"));
                            return;
                        }
                        let _slot = slot;
                        let response = match request {
                            Ok(request) => {
                                let display = truncate_log(escape_log(&request.args.join(" ")));
                                let denied = parse_args(&request.args).is_err();
                                let response = bridge.handle(request);
                                let outcome = if denied {
                                    "DENIED "
                                } else if response.exit_code == 0 {
                                    "ALLOWED"
                                } else {
                                    "ERROR  "
                                };
                                log_line(
                                    &log,
                                    &format!("{outcome} vm {display} -> {}", response.exit_code),
                                );
                                response
                            }
                            Err(error) => {
                                log_line(&log, &format!("ERROR   invalid request: {error}"));
                                Response::error(format!("invalid request: {error}"))
                            }
                        };
                        let _ = serde_json::to_writer(&mut writer, &response);
                        let _ = writer.write_all(b"\n");
                    }
                });
            }
            Err(error) => {
                if last_accept_log
                    .is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(1))
                {
                    log_line(&log, &format!("ERROR   connection: {error}"));
                    last_accept_log = Some(Instant::now());
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn parse_args(args: &[String]) -> Result<VmCommand, String> {
    let Some(verb) = args.first().map(String::as_str) else {
        return Ok(VmCommand::Help);
    };
    match verb {
        "help" if args.len() == 1 => Ok(VmCommand::Help),
        "status" if args.len() == 1 => Ok(VmCommand::Status),
        "list" => Ok(VmCommand::List {
            json: parse_optional_json(&args[1..])?,
        }),
        "info" => {
            let (name, json) = parse_name_and_json(&args[1..])?;
            Ok(VmCommand::Info { name, json })
        }
        "launch" => parse_launch(&args[1..]).map(VmCommand::Launch),
        "start" => parse_single_name(&args[1..]).map(|name| VmCommand::Start { name }),
        "stop" => {
            parse_action(&args[1..], true).map(|(name, force)| VmCommand::Stop { name, force })
        }
        "restart" => {
            parse_action(&args[1..], true).map(|(name, force)| VmCommand::Restart { name, force })
        }
        "delete" => parse_single_name(&args[1..]).map(|name| VmCommand::Delete { name }),
        "eject" => parse_single_name(&args[1..]).map(|name| VmCommand::Eject { name }),
        "screen" => parse_single_name(&args[1..]).map(|name| VmCommand::Screen { name }),
        "console-log" => parse_single_name(&args[1..]).map(|name| VmCommand::ConsoleLog { name }),
        "exec" => parse_exec(&args[1..]),
        "pipe" => parse_pipe(&args[1..]),
        "import" if args.len() == 3 => {
            validate_name(&args[2])?;
            Ok(VmCommand::Import {
                path: args[1].clone(),
                name: args[2].clone(),
            })
        }
        "media" => Ok(VmCommand::Media {
            json: parse_optional_json(&args[1..])?,
        }),
        "media-delete" => parse_single_name(&args[1..]).map(|name| VmCommand::MediaDelete { name }),
        _ => Err(format!("unknown or invalid command\n\n{HELP}")),
    }
}

fn parse_optional_json(args: &[String]) -> Result<bool, String> {
    match args {
        [] => Ok(false),
        [flag] if flag == "--json" => Ok(true),
        _ => Err("expected no arguments or --json".to_string()),
    }
}

fn parse_name_and_json(args: &[String]) -> Result<(String, bool), String> {
    match args {
        [name] => {
            validate_name(name)?;
            Ok((name.clone(), false))
        }
        [name, flag] if flag == "--json" => {
            validate_name(name)?;
            Ok((name.clone(), true))
        }
        _ => Err("usage: vm info NAME [--json]".to_string()),
    }
}

fn parse_single_name(args: &[String]) -> Result<String, String> {
    let [name] = args else {
        return Err("expected exactly one instance or media name".to_string());
    };
    validate_name(name)?;
    Ok(name.clone())
}

fn parse_action(args: &[String], allow_force: bool) -> Result<(String, bool), String> {
    match args {
        [name] => {
            validate_name(name)?;
            Ok((name.clone(), false))
        }
        [name, flag] if allow_force && flag == "--force" => {
            validate_name(name)?;
            Ok((name.clone(), true))
        }
        _ => Err("expected NAME [--force]".to_string()),
    }
}

fn parse_launch(args: &[String]) -> Result<LaunchOptions, String> {
    let Some(name) = args.first() else {
        return Err("usage: vm launch NAME (--image IMAGE | --iso MEDIA) [options]".to_string());
    };
    validate_name(name)?;
    let mut source = None;
    let mut cpus = 2;
    let mut memory = "4GiB".to_string();
    let mut disk = "20GiB".to_string();
    let mut no_secureboot = false;
    let mut persistent = false;
    let mut no_tpm = false;
    let mut idle_stop = None;
    let mut idle_delete = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--image" => {
                let value = required_value(args, &mut index, "--image")?;
                if source.is_some() {
                    return Err("exactly one of --image or --iso is required".to_string());
                }
                source = Some(if value.starts_with("images:") {
                    validate_public_alias(value)?;
                    LaunchSource::PublicImage(value.to_string())
                } else {
                    validate_name(value)?;
                    LaunchSource::LocalImage(value.to_string())
                });
            }
            "--iso" => {
                let value = required_value(args, &mut index, "--iso")?;
                validate_name(value)?;
                if source.is_some() {
                    return Err("exactly one of --image or --iso is required".to_string());
                }
                source = Some(LaunchSource::Iso(value.to_string()));
            }
            "--cpus" => {
                let value = required_value(args, &mut index, "--cpus")?;
                cpus = value
                    .parse::<u8>()
                    .ok()
                    .filter(|value| (1..=64).contains(value))
                    .ok_or_else(|| "CPU count must be an integer from 1 through 64".to_string())?;
            }
            "--memory" => {
                let value = required_value(args, &mut index, "--memory")?;
                validate_size(value, SizeKind::Memory)?;
                memory = value.to_string();
            }
            "--disk" => {
                let value = required_value(args, &mut index, "--disk")?;
                validate_size(value, SizeKind::Disk)?;
                disk = value.to_string();
            }
            "--no-secureboot" => no_secureboot = true,
            "--persistent" => persistent = true,
            "--no-tpm" => no_tpm = true,
            "--idle-stop" => {
                let value = required_value(args, &mut index, "--idle-stop")?;
                idle_stop = Some(parse_idle(value, "--idle-stop", MAX_IDLE_STOP)?);
            }
            "--idle-delete" => {
                let value = required_value(args, &mut index, "--idle-delete")?;
                idle_delete = Some(parse_idle(value, "--idle-delete", MAX_IDLE_DELETE)?);
            }
            flag => return Err(format!("unknown launch option: {flag}")),
        }
        index += 1;
    }
    let source = source.ok_or_else(|| "exactly one of --image or --iso is required".to_string())?;
    let idle_stop = idle_stop.unwrap_or(DEFAULT_IDLE_STOP);
    let idle_delete = match idle_delete {
        Some(_) if !persistent => {
            return Err("--idle-delete applies only to --persistent VMs".to_string());
        }
        Some(value) if value < idle_stop => {
            return Err("--idle-delete must be at least --idle-stop".to_string());
        }
        Some(value) => value,
        None => DEFAULT_IDLE_DELETE.max(idle_stop),
    };
    Ok(LaunchOptions {
        name: name.clone(),
        source,
        cpus,
        memory,
        disk,
        no_secureboot,
        persistent,
        no_tpm,
        idle_stop,
        idle_delete,
    })
}

fn parse_idle(value: &str, flag: &str, maximum: u64) -> Result<u64, String> {
    let error = || {
        format!(
            "{flag} must be a whole number of m, h or d from 1h through {}",
            format_duration(maximum)
        )
    };
    parse_duration(value)
        .filter(|seconds| (MIN_IDLE..=maximum).contains(seconds))
        .ok_or_else(error)
}

/// Seconds in a duration written as a whole number of m, h or d.
pub(crate) fn parse_duration(value: &str) -> Option<u64> {
    let scale = match value.chars().last()? {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return None,
    };
    let digits = &value[..value.len() - 1];
    if digits.is_empty()
        || digits.len() > 6
        || digits.starts_with('0')
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    digits.parse::<u64>().ok().map(|count| count * scale)
}

fn format_duration(seconds: u64) -> String {
    match seconds {
        s if s >= 86_400 && s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s >= 3600 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s >= 3600 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        s => format!("{}m", s / 60),
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn config_value<'a>(instance: &'a Value, key: &str) -> Option<&'a str> {
    instance
        .get("config")
        .and_then(|config| config.get(key))
        .and_then(Value::as_str)
}

fn last_used(instance: &Value) -> Option<u64> {
    config_value(instance, LAST_USED_KEY)?.parse().ok()
}

/// The idle limits stored on a VM, falling back to the defaults.
fn idle_limits(instance: &Value) -> (u64, Option<u64>) {
    let stored = |key| config_value(instance, key).and_then(|value| value.parse::<u64>().ok());
    let stop = stored(IDLE_STOP_KEY).unwrap_or(DEFAULT_IDLE_STOP);
    let delete = is_persistent(instance)
        .then(|| stored(IDLE_DELETE_KEY).unwrap_or(DEFAULT_IDLE_DELETE.max(stop)));
    (stop, delete)
}

fn reap_action(instance: &Value, now: u64) -> Option<Reap> {
    let idle = now.saturating_sub(last_used(instance)?);
    let (stop, delete) = idle_limits(instance);
    if delete.is_some_and(|delete| idle >= delete) {
        return Some(Reap::Delete);
    }
    let stopped = instance.get("status").and_then(Value::as_str) == Some("Stopped");
    if stopped || idle < stop {
        None
    } else if is_persistent(instance) {
        Some(Reap::Stop)
    } else {
        Some(Reap::Delete)
    }
}

fn parse_exec(args: &[String]) -> Result<VmCommand, String> {
    let Some(name) = args.first() else {
        return Err("usage: vm exec NAME [--timeout SECS] -- CMD [ARG...]".to_string());
    };
    validate_name(name)?;
    let mut timeout = DEFAULT_TIMEOUT;
    let mut index = 1;
    if args.get(index).map(String::as_str) == Some("--timeout") {
        let value = required_value(args, &mut index, "--timeout")?;
        let seconds = value
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=3600).contains(value))
            .ok_or_else(|| "exec timeout must be an integer from 1 through 3600".to_string())?;
        timeout = Duration::from_secs(seconds);
        index += 1;
    }
    if args.get(index).map(String::as_str) != Some("--") {
        return Err("vm exec requires -- before the guest command".to_string());
    }
    let command = args[index + 1..].to_vec();
    if command.is_empty() {
        return Err("vm exec requires a guest command after --".to_string());
    }
    Ok(VmCommand::Exec {
        name: name.clone(),
        timeout,
        command,
    })
}

/// `vm pipe NAME -- CMD...` runs CMD as given. Without `--` the words are
/// joined and run by the guest's sh, the way ssh runs a remote command, so
/// tools that take a remote shell (rsync -e) can use `vm pipe` directly.
fn parse_pipe(args: &[String]) -> Result<VmCommand, String> {
    const USAGE: &str = "usage: vm pipe NAME -- CMD [ARG...] or vm pipe NAME COMMAND...";
    let Some((name, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    validate_name(name)?;
    let command = match rest.split_first() {
        Some((separator, command)) if separator == "--" => command.to_vec(),
        Some((first, _)) if first.starts_with('-') => {
            return Err(format!("vm pipe takes no options\n{USAGE}"));
        }
        Some(_) => vec!["sh".to_string(), "-c".to_string(), rest.join(" ")],
        None => Vec::new(),
    };
    if command.is_empty() {
        return Err(USAGE.to_string());
    }
    Ok(VmCommand::Pipe {
        name: name.clone(),
        command,
    })
}

pub(crate) fn required_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .filter(|value| !value.starts_with('-'))
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn valid_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    if bytes.len() > 1 && !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

pub(crate) fn validate_name(value: &str) -> Result<(), String> {
    valid_name(value).then_some(()).ok_or_else(|| {
        format!(
            "invalid name '{value}': use a lowercase letter followed by lowercase letters, digits, or hyphens (maximum 32 characters)"
        )
    })
}

fn validate_public_alias(value: &str) -> Result<(), String> {
    let Some(alias) = value.strip_prefix("images:") else {
        return Err("public images must use images:ALIAS".to_string());
    };
    let bytes = alias.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit());
    let valid = valid
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(*byte, b'.' | b'_' | b'/' | b'-')
        });
    valid
        .then_some(())
        .ok_or_else(|| format!("invalid public image alias '{value}'"))
}

enum SizeKind {
    Memory,
    Disk,
}

fn validate_size(value: &str, kind: SizeKind) -> Result<(), String> {
    let (number, unit) = value
        .strip_suffix("MiB")
        .map(|number| (number, "MiB"))
        .or_else(|| value.strip_suffix("GiB").map(|number| (number, "GiB")))
        .ok_or_else(|| format!("invalid size '{value}': use MiB or GiB"))?;
    if number.is_empty()
        || number.len() > 6
        || number.starts_with('0')
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("invalid size '{value}'"));
    }
    let amount = number
        .parse::<u64>()
        .map_err(|_| "invalid size".to_string())?;
    let mib = if unit == "GiB" {
        amount.checked_mul(1024)
    } else {
        Some(amount)
    }
    .ok_or_else(|| "size is too large".to_string())?;
    let allowed = match kind {
        SizeKind::Memory => (256..=256 * 1024).contains(&mib),
        SizeKind::Disk => (1024..=2000 * 1024).contains(&mib),
    };
    allowed.then_some(()).ok_or_else(|| match kind {
        SizeKind::Memory => "memory must be between 256MiB and 256GiB".to_string(),
        SizeKind::Disk => "disk must be between 1GiB and 2000GiB".to_string(),
    })
}

fn build_launch(
    options: &LaunchOptions,
    pool: &str,
    root_device: &str,
    remote: &str,
    project: &str,
    now: u64,
) -> (Vec<String>, String) {
    let mut config = serde_json::Map::new();
    config.insert(LAST_USED_KEY.to_string(), json!(now.to_string()));
    config.insert(
        IDLE_STOP_KEY.to_string(),
        json!(options.idle_stop.to_string()),
    );
    if options.persistent {
        config.insert(
            IDLE_DELETE_KEY.to_string(),
            json!(options.idle_delete.to_string()),
        );
    }
    config.insert("limits.cpu".to_string(), json!(options.cpus.to_string()));
    config.insert("limits.memory".to_string(), json!(options.memory));
    if options.no_secureboot {
        config.insert("security.secureboot".to_string(), json!("false"));
    }
    let mut devices = serde_json::Map::new();
    devices.insert(
        root_device.to_string(),
        json!({"type": "disk", "path": "/", "pool": pool, "size": options.disk}),
    );
    if let LaunchSource::Iso(name) = &options.source {
        devices.insert(
            "iso".to_string(),
            json!({"type": "disk", "pool": pool, "source": name, "boot.priority": "10"}),
        );
    }
    if !options.no_tpm {
        devices.insert("tpm".to_string(), json!({"type": "tpm"}));
    }
    let body = serde_json::to_string(&json!({
        "ephemeral": !options.persistent,
        "config": config,
        "devices": devices,
    }))
    .expect("launch JSON serialization failed");
    let mut args = vec!["create".to_string(), "--vm".to_string()];
    if !options.persistent {
        args.push("--ephemeral".to_string());
    }
    if matches!(options.source, LaunchSource::Iso(_)) {
        args.push("--empty".to_string());
    }
    args.extend(["--project".to_string(), project.to_string()]);
    match &options.source {
        LaunchSource::PublicImage(alias) => args.push(alias.clone()),
        LaunchSource::LocalImage(alias) => args.push(format!("{remote}:{alias}")),
        LaunchSource::Iso(_) => {}
    }
    args.push(format!("{remote}:{}", options.name));
    (args, body)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaKind {
    Iso,
    Qcow2,
}

fn inspect_media(file: &mut File) -> Result<MediaKind, String> {
    let mut qcow = [0_u8; 104];
    file.seek(SeekFrom::Start(0))
        .map_err(|error| format!("could not inspect import file: {error}"))?;
    let qcow_len = file
        .read(&mut qcow)
        .map_err(|error| format!("could not inspect import file: {error}"))?;
    if qcow_len >= 24 && &qcow[..4] == b"QFI\xfb" {
        let version = u32::from_be_bytes(qcow[4..8].try_into().expect("slice length"));
        if !matches!(version, 2 | 3) {
            return Err(format!(
                "unsupported qcow2 version {version}; expected version 2 or 3"
            ));
        }
        let backing_offset = u64::from_be_bytes(qcow[8..16].try_into().expect("slice length"));
        let backing_size = u32::from_be_bytes(qcow[16..20].try_into().expect("slice length"));
        if backing_offset != 0 || backing_size != 0 {
            return Err("qcow2 images with a backing file are not allowed".to_string());
        }
        if version == 2 && qcow_len < 72 {
            return Err("truncated qcow2 version 2 header".to_string());
        }
        if version == 3 {
            if qcow_len < 80 {
                return Err("truncated qcow2 version 3 header".to_string());
            }
            let incompatible = u64::from_be_bytes(qcow[72..80].try_into().expect("slice length"));
            if incompatible & (1 << 2) != 0 {
                return Err("qcow2 external data files are not allowed".to_string());
            }
        }
        return Ok(MediaKind::Qcow2);
    }
    let mut iso = [0_u8; 5];
    file.seek(SeekFrom::Start(0x8001))
        .map_err(|error| format!("could not inspect import file: {error}"))?;
    if file.read_exact(&mut iso).is_ok() && &iso == b"CD001" {
        return Ok(MediaKind::Iso);
    }
    Err("unsupported disk image; ISO files need a CD001 primary volume descriptor, and raw disk images must be converted with `qemu-img convert -O qcow2 INPUT OUTPUT.qcow2`".to_string())
}

fn clean_container_relative(path: &Path) -> Result<PathBuf, String> {
    let relative = path
        .strip_prefix("/workspace")
        .map_err(|_| "absolute import paths must be inside /workspace".to_string())?;
    clean_relative(relative)
}

fn clean_relative(path: &Path) -> Result<PathBuf, String> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => result.push(value),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(
                    "import path must not contain '..'; use an absolute /workspace/... path"
                        .to_string(),
                );
            }
        }
    }
    Ok(result)
}

fn make_metadata_tarball(runtime_dir: &Path) -> Result<PathBuf, String> {
    let temp_root = env::temp_dir();
    let runtime_canonical =
        fs::canonicalize(runtime_dir).unwrap_or_else(|_| runtime_dir.to_path_buf());
    let temp_canonical = fs::canonicalize(&temp_root).unwrap_or_else(|_| temp_root.clone());
    if temp_canonical.starts_with(&runtime_canonical) {
        return Err(
            "refusing to write image metadata inside the container-visible proxy runtime directory"
                .to_string(),
        );
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))?;
    let architecture = match env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "powerpc64" if cfg!(target_endian = "little") => "ppc64le",
        "s390x" => "s390x",
        other => {
            return Err(format!(
                "unsupported host architecture for Incus VMs: {other}"
            ));
        }
    };
    let metadata = format!(
        "architecture: {architecture}\ncreation_date: {}\nproperties:\n  description: Imported by claude-sandbox VM bridge\n",
        now.as_secs()
    );
    for attempt in 0..100_u32 {
        let path = temp_root.join(format!(
            "claude-sandbox-vm-metadata-{}-{}-{attempt}.tar.gz",
            process::id(),
            now.as_nanos()
        ));
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("could not create image metadata: {error}")),
        };
        let encoder = GzEncoder::new(file, Compression::default());
        let mut archive = Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o600);
        header.set_size(metadata.len() as u64);
        header.set_mtime(now.as_secs());
        header.set_cksum();
        archive
            .append_data(&mut header, "metadata.yaml", metadata.as_bytes())
            .map_err(|error| format!("could not write image metadata: {error}"))?;
        let encoder = archive
            .into_inner()
            .map_err(|error| format!("could not finish image metadata: {error}"))?;
        encoder
            .finish()
            .map_err(|error| format!("could not finish compressed image metadata: {error}"))?;
        return Ok(path);
    }
    Err("could not allocate a private image metadata file".to_string())
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path).find_map(|directory| executable_in(&directory, name))
}

pub(crate) fn executable_in(directory: &Path, name: &str) -> Option<PathBuf> {
    let candidate = directory.join(name);
    let metadata = fs::metadata(&candidate).ok()?;
    if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
        fs::canonicalize(candidate).ok()
    } else {
        None
    }
}

fn client_config_has_remote(conf_dir: &Path, remote: &str) -> bool {
    fs::read_to_string(conf_dir.join("config.yml"))
        .is_ok_and(|config| incus_console::remote_config(&config, remote).is_some())
}

fn read_capped(mut reader: impl Read, limit: usize, stream: &str) -> Vec<u8> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let remaining = limit.saturating_sub(output.len());
                output.extend_from_slice(&buffer[..count.min(remaining)]);
                truncated |= count > remaining;
            }
        }
    }
    if truncated {
        let notice = format!("\n[vm: {stream} truncated after {limit} bytes]\n");
        append_notice_capped(&mut output, limit, &notice);
    }
    output
}

fn append_notice_capped(output: &mut Vec<u8>, limit: usize, notice: &str) {
    output.truncate(limit.saturating_sub(notice.len()));
    output.extend_from_slice(notice.as_bytes());
}

fn output_error(output: &CommandOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if detail.is_empty() {
        format!("Incus client exited with {}", output.status)
    } else {
        detail.to_string()
    }
}

fn command_response(output: CommandOutput) -> Response {
    Response {
        exit_code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn push_tpm_hint(response: &mut Response, options: &LaunchOptions) {
    if !options.no_tpm && response.stderr.to_ascii_lowercase().contains("tpm") {
        response
            .stderr
            .push_str("vm: the host may lack swtpm; retry with --no-tpm\n");
    }
}

/// One `vm pipe` frame: a kind byte, a big-endian u32 length, the payload.
fn write_pipe_frame(writer: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(payload);
    writer.write_all(&frame)
}

/// Reads one frame; `None` when the stream ends, an error for a frame over
/// PIPE_FRAME_LIMIT or a stream cut mid-frame.
fn read_pipe_frame(reader: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0; 5];
    let mut filled = 0;
    while filled < header.len() {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if length > PIPE_FRAME_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Ok(Some((header[0], payload)))
}

fn write_response_frames(writer: &mut impl Write, response: &Response) -> io::Result<()> {
    for (kind, text) in [
        (FRAME_STDOUT, &response.stdout),
        (FRAME_STDERR, &response.stderr),
    ] {
        for chunk in text.as_bytes().chunks(PIPE_CHUNK) {
            write_pipe_frame(writer, kind, chunk)?;
        }
    }
    write_pipe_frame(writer, FRAME_EXIT, &response.exit_code.to_be_bytes())
}

fn json_response(value: &Value) -> Response {
    match serde_json::to_string_pretty(value) {
        Ok(output) => Response::ok(format!("{output}\n")),
        Err(error) => Response::error(format!("could not serialize response: {error}")),
    }
}

fn unwrap_metadata(value: Value) -> Value {
    value
        .as_object()
        .and_then(|object| object.get("metadata"))
        .cloned()
        .unwrap_or(value)
}

fn summarize_instances(value: &Value) -> Value {
    Value::Array(
        value
            .as_array()
            .into_iter()
            .flatten()
            .map(summarize_instance)
            .collect(),
    )
}

fn summarize_instance(instance: &Value) -> Value {
    let mut ipv4 = Vec::new();
    let mut ipv6 = Vec::new();
    if let Some(network) = instance
        .get("state")
        .and_then(|state| state.get("network"))
        .and_then(Value::as_object)
    {
        for interface in network.values() {
            for address in interface
                .get("addresses")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let value = address.get("address").and_then(Value::as_str);
                match address.get("family").and_then(Value::as_str) {
                    Some("inet") => ipv4.extend(value.map(str::to_string)),
                    Some("inet6") => ipv6.extend(value.map(str::to_string)),
                    _ => {}
                }
            }
        }
    }
    let config = instance.get("config").and_then(Value::as_object);
    json!({
        "name": instance.get("name").and_then(Value::as_str).unwrap_or(""),
        "status": instance.get("status").and_then(Value::as_str).unwrap_or(""),
        "ipv4": ipv4,
        "ipv6": ipv6,
        "cpus": config.and_then(|c| c.get("limits.cpu")).and_then(Value::as_str).unwrap_or(""),
        "memory": config.and_then(|c| c.get("limits.memory")).and_then(Value::as_str).unwrap_or(""),
        "persistent": is_persistent(instance),
        "last_used": last_used(instance),
        "idle_stop": idle_limits(instance).0,
        "idle_delete": idle_limits(instance).1,
    })
}

fn is_persistent(instance: &Value) -> bool {
    instance.get("ephemeral").and_then(Value::as_bool) == Some(false)
}

fn portal_instance(instance: &Value) -> Value {
    let summary = summarize_instance(instance);
    let config = instance
        .get("expanded_config")
        .or_else(|| instance.get("config"));
    let setting = |key: &str| {
        config
            .and_then(|config| config.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let state = instance.get("state");
    let figure = |path: &[&str]| {
        path.iter()
            .try_fold(state?, |value, key| value.get(*key))
            .and_then(Value::as_i64)
            .and_then(|value| u64::try_from(value).ok())
            .filter(|value| *value > 0)
    };
    let (root_name, root_size) = instance
        .get("expanded_devices")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .find(|(_, device)| {
            device.get("type").and_then(Value::as_str) == Some("disk")
                && device.get("path").and_then(Value::as_str) == Some("/")
        })
        .map(|(name, device)| {
            (
                name.as_str(),
                device
                    .get("size")
                    .and_then(Value::as_str)
                    .and_then(size_bytes),
            )
        })
        .unwrap_or(("root", None));
    let (mut received, mut sent) = (0_u64, 0_u64);
    for (name, interface) in state
        .and_then(|state| state.get("network"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if name == "lo" {
            continue;
        }
        let counter = |key: &str| {
            interface
                .get("counters")
                .and_then(|counters| counters.get(key))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        received = received.saturating_add(counter("bytes_received"));
        sent = sent.saturating_add(counter("bytes_sent"));
    }
    let memory_limit = size_bytes(setting("limits.memory"));
    json!({
        "name": summary["name"],
        "status": summary["status"],
        "persistent": summary["persistent"],
        "last_used": summary["last_used"],
        "idle_stop": summary["idle_stop"],
        "idle_delete": summary["idle_delete"],
        "ipv4": summary["ipv4"],
        "image": setting("image.description"),
        "created_at": instance.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "started_at": instance.get("last_used_at").and_then(Value::as_str).unwrap_or(""),
        "cpus": setting("limits.cpu").parse::<u64>().ok(),
        "cpu_usage_ns": figure(&["cpu", "usage"]),
        "memory_usage": figure(&["memory", "usage"]),
        "memory_total": figure(&["memory", "total"]).or(memory_limit),
        "memory_limit": memory_limit,
        "disk_usage": figure(&["disk", root_name, "usage"]),
        "disk_total": figure(&["disk", root_name, "total"]).or(root_size),
        "rx_bytes": received,
        "tx_bytes": sent,
        "processes": figure(&["processes"]),
    })
}

/// Incus sizes as bytes: a plain number, or one with a decimal or binary unit.
fn size_bytes(value: &str) -> Option<u64> {
    let value = value.trim();
    let split = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number = number.parse::<u64>().ok()?;
    let scale: u64 = match unit.trim() {
        "" | "B" => 1,
        "kB" | "KB" => 1000,
        "MB" => 1000_u64.pow(2),
        "GB" => 1000_u64.pow(3),
        "TB" => 1000_u64.pow(4),
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        _ => return None,
    };
    number.checked_mul(scale)
}

fn idle_report(summary: &Value) -> String {
    let mut report = format!(
        "idle stop after: {}\n",
        format_duration(summary["idle_stop"].as_u64().unwrap_or(DEFAULT_IDLE_STOP))
    );
    if let Some(delete) = summary["idle_delete"].as_u64() {
        report.push_str(&format!("idle delete after: {}\n", format_duration(delete)));
    }
    if let Some(last) = summary["last_used"].as_u64() {
        report.push_str(&format!(
            "idle for: {}\n",
            format_duration(unix_now().saturating_sub(last))
        ));
    }
    report
}

fn lifetime(summary: &Value) -> &'static str {
    if summary["persistent"] == true {
        "persistent"
    } else {
        "ephemeral"
    }
}

fn string_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or("")
}

fn string_array<'a>(value: &'a Value, field: &str) -> Vec<&'a str> {
    value
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn connection_refused(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("connection refused")
        || lower.contains("connect: connection")
        || lower.contains("no route to host")
}

fn certificate_not_trusted(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("not trusted") || lower.contains("certificate is not trusted")
}

fn visible_projects(projects: &Value) -> Option<Vec<&str>> {
    projects
        .as_array()?
        .iter()
        .map(|project| project.get("name").and_then(Value::as_str))
        .collect()
}

pub(crate) fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn escape_log(value: &str) -> String {
    value.chars().flat_map(char::escape_default).collect()
}

pub(crate) fn truncate_log(value: String) -> String {
    const LIMIT: usize = 512;
    const MARKER: &str = "…[truncated]";
    if value.chars().count() <= LIMIT {
        return value;
    }
    value
        .chars()
        .take(LIMIT - MARKER.chars().count())
        .chain(MARKER.chars())
        .collect()
}

pub(crate) fn reserve_connection(count: &AtomicUsize, maximum: usize) -> bool {
    let mut current = count.load(Ordering::Acquire);
    loop {
        if current >= maximum {
            return false;
        }
        match count.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return true,
            Err(updated) => current = updated,
        }
    }
}

fn shutdown_connections(connections: &Mutex<HashMap<u64, RelayConnection>>) {
    for connection in connections
        .lock()
        .expect("relay connection lock poisoned")
        .values()
    {
        let _ = connection.client.shutdown(Shutdown::Both);
        if let Some(upstream) = &connection.upstream {
            upstream.shutdown();
        }
    }
}

pub(crate) fn canonicalize_for_comparison(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        return path;
    }
    let mut current = path;
    let mut missing = Vec::new();
    while let Some(name) = current.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent;
        if let Ok(mut base) = fs::canonicalize(current) {
            for component in missing.iter().rev() {
                base.push(component);
            }
            return base;
        }
    }
    path.to_path_buf()
}

pub(crate) fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::incus_console::test_certs::{CLIENT_CERT, CLIENT_KEY, SERVER_CERT, SERVER_KEY};
    use crate::websocket::{Opcode, read_frame, write_frame};
    use rustls::client::danger::HandshakeSignatureValid;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{
        DigitallySignedStruct, DistinguishedName, ServerConfig, ServerConnection, SignatureScheme,
        StreamOwned,
    };
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::mpsc;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let value = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let path = env::temp_dir().join(format!(
            "claude-sandbox-vm-{label}-{}-{value}",
            process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn executable(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn test_bridge(root: &Path, incus_bin: &Path) -> IncusBridge {
        let home = root.join("home");
        let workspace = root.join("workspace");
        let runtime = root.join("runtime");
        fs::create_dir_all(home.join(".claude-sandbox/incus")).unwrap();
        fs::write(
            home.join(".claude-sandbox/incus/config.yml"),
            "remotes:\n  claude-sandbox:\n    addr: https://127.0.0.1:8443\n",
        )
        .unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        let bridge = IncusBridge::new(&home, &workspace, &runtime);
        *bridge.incus_bin.lock().unwrap() = Some(incus_bin.to_path_buf());
        bridge
    }

    #[test]
    fn names_and_aliases_reject_flag_smuggling() {
        for valid in ["a", "vm-1", "a123", &format!("a{}z", "1".repeat(30))] {
            assert!(validate_name(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "--project",
            "A",
            "a_1",
            "a-",
            "1a",
            "",
            &format!("a{}", "1".repeat(32)),
        ] {
            assert!(validate_name(invalid).is_err(), "{invalid}");
        }
        assert!(validate_public_alias("images:ubuntu/24.04").is_ok());
        assert!(validate_public_alias("other:ubuntu").is_err());
        assert!(validate_public_alias("images:Ubuntu").is_err());
        assert!(validate_public_alias("images:foo:bar").is_err());
    }

    #[test]
    fn portal_summary_reads_limits_and_usage() {
        let instance = json!({
            "name": "web",
            "status": "Running",
            "created_at": "2026-10-20T08:00:00Z",
            "config": {"limits.cpu": "2"},
            "expanded_config": {
                "limits.cpu": "2",
                "limits.memory": "4GiB",
                "image.description": "Ubuntu noble amd64"
            },
            "expanded_devices": {
                "root": {"type": "disk", "path": "/", "pool": "default", "size": "20GiB"},
                "iso": {"type": "disk", "pool": "default", "source": "installer"}
            },
            "state": {
                "cpu": {"usage": 5_000_000_000_u64},
                "memory": {"usage": 1_073_741_824_u64, "total": 0},
                "disk": {"root": {"usage": 3_221_225_472_u64}},
                "network": {
                    "lo": {"counters": {"bytes_received": 999, "bytes_sent": 999}},
                    "enp5s0": {
                        "addresses": [{"family": "inet", "address": "10.0.0.5"}],
                        "counters": {"bytes_received": 100, "bytes_sent": 40}
                    }
                },
                "processes": -1
            }
        });
        let summary = portal_instance(&instance);
        assert_eq!(summary["image"], "Ubuntu noble amd64");
        assert_eq!(summary["cpus"], 2);
        assert_eq!(summary["cpu_usage_ns"], 5_000_000_000_u64);
        assert_eq!(summary["memory_total"], 4_u64 << 30);
        assert_eq!(summary["disk_usage"], 3_u64 << 30);
        assert_eq!(summary["disk_total"], 20_u64 << 30);
        assert_eq!(summary["rx_bytes"], 100);
        assert_eq!(summary["tx_bytes"], 40);
        assert_eq!(summary["ipv4"], json!(["10.0.0.5"]));
        assert!(summary["processes"].is_null());
        assert!(
            portal_instance(&json!({"name": "new", "status": "Stopped"}))["memory_usage"].is_null()
        );
        assert_eq!(size_bytes("512MB"), Some(512_000_000));
        assert_eq!(size_bytes("1.5GiB"), None);
    }

    #[test]
    fn sizes_enforce_units_and_ranges() {
        assert!(validate_size("256MiB", SizeKind::Memory).is_ok());
        assert!(validate_size("256GiB", SizeKind::Memory).is_ok());
        assert!(validate_size("255MiB", SizeKind::Memory).is_err());
        assert!(validate_size("257GiB", SizeKind::Memory).is_err());
        assert!(validate_size("1GiB", SizeKind::Disk).is_ok());
        assert!(validate_size("1024MiB", SizeKind::Disk).is_ok());
        assert!(validate_size("2000GiB", SizeKind::Disk).is_ok());
        assert!(validate_size("1023MiB", SizeKind::Disk).is_err());
        assert!(validate_size("020GiB", SizeKind::Disk).is_err());
    }

    #[test]
    fn parser_requires_controlled_shapes() {
        assert!(matches!(
            parse_args(&strings(&["stop", "test", "--force"])),
            Ok(VmCommand::Stop { force: true, .. })
        ));
        assert!(parse_args(&strings(&["stop", "--project"])).is_err());
        assert!(matches!(
            parse_args(&strings(&["eject", "test"])),
            Ok(VmCommand::Eject { .. })
        ));
        assert!(parse_args(&strings(&["eject", "test", "root"])).is_err());
        assert!(parse_args(&strings(&["exec", "test", "id"])).is_err());
        assert!(parse_args(&strings(&["exec", "test", "--", "--project"])).is_ok());
        assert!(parse_args(&strings(&["launch", "test", "--image", "--project"])).is_err());
        assert!(matches!(
            parse_args(&strings(&[
                "launch",
                "test",
                "--image",
                "images:debian/13",
                "--persistent"
            ])),
            Ok(VmCommand::Launch(LaunchOptions {
                persistent: true,
                ..
            }))
        ));
        assert!(matches!(
            parse_args(&strings(&["start", "test"])),
            Ok(VmCommand::Start { .. })
        ));
        assert!(parse_args(&strings(&["start", "test", "--force"])).is_err());
    }

    #[test]
    fn launch_builds_each_source_without_agent_configuration() {
        let base = LaunchOptions {
            name: "test".to_string(),
            source: LaunchSource::PublicImage("images:ubuntu/24.04".to_string()),
            cpus: 3,
            memory: "8GiB".to_string(),
            disk: "40GiB".to_string(),
            no_secureboot: true,
            persistent: false,
            no_tpm: false,
            idle_stop: DEFAULT_IDLE_STOP,
            idle_delete: DEFAULT_IDLE_DELETE,
        };
        let (public_args, public_body) =
            build_launch(&base, "pool", "system", REMOTE, PROJECT, 1000);
        assert_eq!(
            public_args,
            strings(&[
                "create",
                "--vm",
                "--ephemeral",
                "--project",
                "claude-sandbox",
                "images:ubuntu/24.04",
                "claude-sandbox:test",
            ])
        );
        let body: Value = serde_json::from_str(&public_body).unwrap();
        assert_eq!(body["ephemeral"], true);
        assert_eq!(body["config"]["limits.cpu"], "3");
        assert_eq!(body["config"]["security.secureboot"], "false");
        assert_eq!(body["devices"]["system"]["pool"], "pool");
        assert!(body["devices"].get("root").is_none());
        assert_eq!(body["devices"]["tpm"], json!({"type": "tpm"}));

        let mut local = base.clone();
        local.source = LaunchSource::LocalImage("installer".to_string());
        local.no_secureboot = false;
        local.no_tpm = true;
        let (local_args, local_body) =
            build_launch(&local, "pool", "system", REMOTE, PROJECT, 1000);
        assert_eq!(
            local_args,
            strings(&[
                "create",
                "--vm",
                "--ephemeral",
                "--project",
                "claude-sandbox",
                "claude-sandbox:installer",
                "claude-sandbox:test",
            ])
        );
        let body: Value = serde_json::from_str(&local_body).unwrap();
        assert!(body["config"].get("security.secureboot").is_none());
        assert!(body["devices"].get("tpm").is_none());

        let mut iso = base;
        iso.source = LaunchSource::Iso("ubuntu-iso".to_string());
        let (iso_args, iso_body) = build_launch(&iso, "pool", "system", REMOTE, PROJECT, 1000);
        assert_eq!(
            iso_args,
            strings(&[
                "create",
                "--vm",
                "--ephemeral",
                "--empty",
                "--project",
                "claude-sandbox",
                "claude-sandbox:test",
            ])
        );
        let body: Value = serde_json::from_str(&iso_body).unwrap();
        assert_eq!(body["devices"]["iso"]["source"], "ubuntu-iso");
        assert_eq!(body["devices"]["iso"]["boot.priority"], "10");

        let mut persistent = iso;
        persistent.persistent = true;
        let (persistent_args, persistent_body) =
            build_launch(&persistent, "pool", "system", REMOTE, PROJECT, 1000);
        assert!(!persistent_args.contains(&"--ephemeral".to_string()));
        let body: Value = serde_json::from_str(&persistent_body).unwrap();
        assert_eq!(body["ephemeral"], false);
    }

    #[test]
    fn media_headers_are_strict() {
        let root = temp_dir("headers");
        let qcow_path = root.join("disk.qcow2");
        let mut qcow = vec![0_u8; 104];
        qcow[..4].copy_from_slice(b"QFI\xfb");
        qcow[4..8].copy_from_slice(&3_u32.to_be_bytes());
        fs::write(&qcow_path, &qcow).unwrap();
        assert_eq!(
            inspect_media(&mut File::open(&qcow_path).unwrap()),
            Ok(MediaKind::Qcow2)
        );
        qcow[15] = 1;
        fs::write(&qcow_path, &qcow).unwrap();
        assert!(
            inspect_media(&mut File::open(&qcow_path).unwrap())
                .unwrap_err()
                .contains("backing file")
        );
        qcow[15] = 0;
        qcow[79] = 4;
        fs::write(&qcow_path, &qcow).unwrap();
        assert!(
            inspect_media(&mut File::open(&qcow_path).unwrap())
                .unwrap_err()
                .contains("external")
        );

        let iso_path = root.join("install.iso");
        let mut iso = vec![0_u8; 0x8006];
        iso[0x8001..0x8006].copy_from_slice(b"CD001");
        fs::write(&iso_path, iso).unwrap();
        assert_eq!(
            inspect_media(&mut File::open(&iso_path).unwrap()),
            Ok(MediaKind::Iso)
        );
        fs::write(&iso_path, b"raw disk").unwrap();
        assert!(
            inspect_media(&mut File::open(&iso_path).unwrap())
                .unwrap_err()
                .contains("qemu-img")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_file_is_pinned_and_confined() {
        use std::os::unix::fs::symlink;
        let root = temp_dir("workspace");
        let runtime = temp_dir("runtime");
        let home = temp_dir("home");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/good.iso"), b"data").unwrap();
        symlink("/etc/passwd", root.join("sub/bad.iso")).unwrap();
        let bridge = IncusBridge::new(&home, &root, &runtime);
        let result = bridge.open_workspace_file("good.iso", Some("/workspace/sub"));
        assert!(result.is_ok(), "{result:?}");
        assert!(
            bridge
                .open_workspace_file("bad.iso", Some("/workspace/sub"))
                .is_err()
        );
        assert!(
            bridge
                .open_workspace_file("../good.iso", Some("/workspace/sub"))
                .is_err()
        );
        assert!(
            bridge
                .open_workspace_file("/etc/passwd", Some("/workspace"))
                .is_err()
        );
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(runtime);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn preflight_accepts_restricted_setup_and_fails_open_default_project() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("preflight");
        let fake = root.join("incus");
        executable(
            &fake,
            r#"#!/usr/bin/python3
import json, pathlib, sys
a = sys.argv[1:]
if "--project" in a:
    print("Error: --project cannot be used with the query command", file=sys.stderr)
    raise SystemExit(1)
if len(a) != 2 or a[0] != "query":
    raise SystemExit(2)
url = a[1]
if url == "claude-sandbox:/1.0/projects?recursion=1":
    names = ["claude-sandbox"]
    if pathlib.Path(__file__).with_name("allow-default").exists():
        names.insert(0, "default")
    print(json.dumps([{"name": name} for name in names]))
elif url == "claude-sandbox:/1.0/projects/claude-sandbox?project=claude-sandbox":
    config = {"restricted": "true", "limits.virtual-machines": "2", "limits.cpu": "4", "limits.memory": "8GiB", "limits.disk": "100GiB"}
    if pathlib.Path(__file__).with_name("missing-limits").exists():
        del config["limits.disk"]
    if pathlib.Path(__file__).with_name("disabled-storage").exists():
        config["features.storage.volumes"] = "false"
    print(json.dumps({"config": config}))
elif url == "claude-sandbox:/1.0/profiles/default?project=claude-sandbox":
    print(json.dumps({"devices": {"root": {"type": "disk", "path": "/", "pool": "default"}, "eth0": {"type": "nic"}}}))
elif url == "claude-sandbox:/1.0":
    print(json.dumps({"auth": "trusted"}))
else:
    raise SystemExit("unexpected query URL: " + url)
"#,
        );
        let bridge = test_bridge(&root, &fake);
        let report = bridge.preflight_report_inner(false);
        assert!(preflight_is_healthy(&report), "{report}");

        fs::write(root.join("allow-default"), b"").unwrap();
        let report = bridge.preflight_report_inner(false);
        assert!(!preflight_is_healthy(&report));
        assert!(report.contains("can also see other projects (default"));
        fs::remove_file(root.join("allow-default")).unwrap();

        fs::write(root.join("missing-limits"), b"").unwrap();
        let report = bridge.preflight_report_inner(false);
        assert!(!preflight_is_healthy(&report));
        assert!(report.contains("limits.disk"));
        fs::remove_file(root.join("missing-limits")).unwrap();

        fs::write(root.join("disabled-storage"), b"").unwrap();
        let report = bridge.preflight_report_inner(false);
        assert!(!preflight_is_healthy(&report));
        assert!(report.contains("features.storage.volumes"));
        fs::remove_file(root.join("disabled-storage")).unwrap();

        let mut overlap_bridge = bridge.clone();
        overlap_bridge.conf_dir = overlap_bridge.workspace_root.join(".claude-sandbox/incus");
        fs::create_dir_all(&overlap_bridge.conf_dir).unwrap();
        fs::write(
            overlap_bridge.conf_dir.join("config.yml"),
            "remotes:\n  claude-sandbox:\n    addr: https://127.0.0.1:8443\n",
        )
        .unwrap();
        let report = overlap_bridge.preflight_report_inner(false);
        assert!(!preflight_is_healthy(&report));
        assert!(report.contains("exposes the Incus client key"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_uses_private_snapshot_and_cleans_it_up() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("import-snapshot");
        let fake = root.join("incus");
        executable(
            &fake,
            r#"#!/usr/bin/python3
import hashlib, json, pathlib, sys
a = sys.argv[1:]
root = pathlib.Path(__file__).parent
if a and a[0] == "query":
    url = a[-1]
    if "/profiles/default" in url:
        print(json.dumps({"devices": {"system": {"type": "disk", "path": "/", "pool": "default"}}}))
    else:
        print("[]")
    raise SystemExit(0)
if len(a) >= 2 and a[0:2] == ["image", "import"]:
    source = root / "workspace" / "disk.qcow2"
    original = source.read_bytes()
    changed = bytearray(original)
    changed[15] = 1
    source.write_bytes(changed)
    uploaded = sys.stdin.buffer.read()
    (root / "hashes").write_text(hashlib.sha256(original).hexdigest() + "\n" + hashlib.sha256(uploaded).hexdigest() + "\n")
    raise SystemExit(0)
raise SystemExit(2)
"#,
        );
        let bridge = test_bridge(&root, &fake);
        let mut qcow = vec![0_u8; 104];
        qcow[..4].copy_from_slice(b"QFI\xfb");
        qcow[4..8].copy_from_slice(&3_u32.to_be_bytes());
        fs::write(root.join("workspace/disk.qcow2"), &qcow).unwrap();

        let response = bridge.import_opened(
            File::open(root.join("workspace/disk.qcow2")).unwrap(),
            "disk",
        );
        assert_eq!(response.exit_code, 0, "{}", response.stderr);
        let hashes = fs::read_to_string(root.join("hashes")).unwrap();
        let hashes: Vec<&str> = hashes.lines().collect();
        assert_eq!(hashes[0], hashes[1]);
        assert_eq!(fs::read_dir(&bridge.snapshot_dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_rejects_file_over_bridge_cap() {
        let root = temp_dir("import-cap");
        let fake = root.join("incus");
        executable(&fake, "#!/bin/sh\nexit 2\n");
        let mut bridge = test_bridge(&root, &fake);
        bridge.max_import_size = 8;
        fs::write(root.join("workspace/large.img"), b"123456789").unwrap();
        let response = bridge.import_opened(
            File::open(root.join("workspace/large.img")).unwrap(),
            "large",
        );
        assert_ne!(response.exit_code, 0);
        assert!(response.stderr.contains("8 byte maximum"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn launch_deletes_instance_when_start_fails() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("launch-cleanup");
        let fake = root.join("incus");
        executable(
            &fake,
            r#"#!/usr/bin/python3
import json, os, pathlib, sys
p = pathlib.Path(__file__).with_name("calls")
with p.open("a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
pathlib.Path(__file__).with_name("environment").write_text(json.dumps(dict(os.environ)))
a = sys.argv[1:]
if a and a[0] == "query" and "/profiles/default" in a[-1]:
    print(json.dumps({"devices": {"root": {"type": "disk", "path": "/", "pool": "default"}}}))
    raise SystemExit(0)
if a and a[0] == "query" and "/instances?" in a[-1]:
    print(json.dumps([{"name": "kept", "ephemeral": False}]))
    raise SystemExit(0)
if a and a[0] == "create":
    pathlib.Path(__file__).with_name("stdin").write_bytes(sys.stdin.buffer.read())
    raise SystemExit(0)
if a and a[0] == "start":
    print("start failed", file=sys.stderr)
    raise SystemExit(1)
raise SystemExit(0)
"#,
        );
        let bridge = test_bridge(&root, &fake);
        let response = bridge.launch(&LaunchOptions {
            name: "test".to_string(),
            source: LaunchSource::PublicImage("images:ubuntu/24.04".to_string()),
            cpus: 2,
            memory: "4GiB".to_string(),
            disk: "20GiB".to_string(),
            no_secureboot: false,
            persistent: false,
            no_tpm: false,
            idle_stop: DEFAULT_IDLE_STOP,
            idle_delete: DEFAULT_IDLE_DELETE,
        });
        assert_ne!(response.exit_code, 0);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line.starts_with("delete --force "))
        );
        let environment: Value =
            serde_json::from_slice(&fs::read(root.join("environment")).unwrap()).unwrap();
        assert_eq!(
            environment,
            json!({
                "HOME": root.join("home"),
                "INCUS_CONF": root.join("home/.claude-sandbox/incus"),
                "LC_ALL": "C",
                "PATH": "/nonexistent",
            })
        );
        let stdin: Value = serde_json::from_slice(&fs::read(root.join("stdin")).unwrap()).unwrap();
        assert_eq!(stdin["ephemeral"], true);
        assert_eq!(stdin["config"]["limits.cpu"], "2");
        assert_eq!(stdin["devices"]["root"]["size"], "20GiB");

        fs::remove_file(root.join("calls")).unwrap();
        let response = bridge.launch(&LaunchOptions {
            name: "kept".to_string(),
            source: LaunchSource::PublicImage("images:ubuntu/24.04".to_string()),
            cpus: 2,
            memory: "4GiB".to_string(),
            disk: "20GiB".to_string(),
            no_secureboot: false,
            persistent: false,
            no_tpm: false,
            idle_stop: DEFAULT_IDLE_STOP,
            idle_delete: DEFAULT_IDLE_DELETE,
        });
        assert!(response.stderr.contains("'kept' already exists"));
        bridge.launching.lock().unwrap().insert("busy".to_string());
        let response = bridge.launch(&LaunchOptions {
            name: "busy".to_string(),
            source: LaunchSource::PublicImage("images:ubuntu/24.04".to_string()),
            cpus: 2,
            memory: "4GiB".to_string(),
            disk: "20GiB".to_string(),
            no_secureboot: false,
            persistent: true,
            no_tpm: false,
            idle_stop: DEFAULT_IDLE_STOP,
            idle_delete: DEFAULT_IDLE_DELETE,
        });
        assert!(response.stderr.contains("already being launched"));
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(!calls.contains("create") && !calls.contains("delete"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn idle_durations_are_bounded() {
        assert_eq!(parse_idle("6h", "--idle-stop", MAX_IDLE_STOP), Ok(6 * 3600));
        assert_eq!(parse_idle("90m", "--idle-stop", MAX_IDLE_STOP), Ok(5400));
        assert_eq!(
            parse_idle("7d", "--idle-stop", MAX_IDLE_STOP),
            Ok(MAX_IDLE_STOP)
        );
        for bad in [
            "59m", "8d", "06h", "h", "1.5h", "-1h", "+1h", "1w", "", "1000000h", "é", "1é", "éh",
        ] {
            assert!(
                parse_idle(bad, "--idle-stop", MAX_IDLE_STOP).is_err(),
                "{bad}"
            );
        }
        assert_eq!(format_duration(6 * 3600), "6h");
        assert_eq!(format_duration(86_400), "1d");
        assert_eq!(format_duration(5400), "1h 30m");
        assert_eq!(format_duration(59), "0m");

        let launch = |extra: &[&str]| {
            let mut args = strings(&["test", "--image", "images:debian/13"]);
            args.extend(strings(extra));
            parse_launch(&args)
        };
        let defaults = launch(&[]).unwrap();
        assert_eq!(
            (defaults.idle_stop, defaults.idle_delete),
            (6 * 3600, 24 * 3600)
        );
        let long = launch(&["--persistent", "--idle-stop", "2d"]).unwrap();
        assert_eq!(long.idle_delete, 2 * 86_400);
        assert!(launch(&["--idle-delete", "2d"]).is_err());
        assert!(launch(&["--persistent", "--idle-stop", "2d", "--idle-delete", "1d"]).is_err());
        assert!(launch(&["--persistent", "--idle-delete", "31d"]).is_err());
        let set = launch(&["--persistent", "--idle-stop", "2h", "--idle-delete", "3d"]).unwrap();
        assert_eq!((set.idle_stop, set.idle_delete), (7200, 3 * 86_400));

        let (_, body) = build_launch(&set, "pool", "root", REMOTE, PROJECT, 1234);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["config"][LAST_USED_KEY], "1234");
        assert_eq!(body["config"][IDLE_STOP_KEY], "7200");
        assert_eq!(body["config"][IDLE_DELETE_KEY], "259200");
        let (_, body) = build_launch(&defaults, "pool", "root", REMOTE, PROJECT, 1234);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert!(body["config"].get(IDLE_DELETE_KEY).is_none());
    }

    #[test]
    fn idle_vms_are_stopped_then_deleted() {
        let vm = |status: &str, ephemeral: bool, last: Option<u64>, extra: Value| {
            let mut config = json!({});
            if let Some(last) = last {
                config[LAST_USED_KEY] = json!(last.to_string());
            }
            for (key, value) in extra.as_object().into_iter().flatten() {
                config[key] = value.clone();
            }
            json!({"name": "vm", "status": status, "ephemeral": ephemeral, "config": config})
        };
        let hour = 3600;
        let now = 100 * hour;
        let ago = |hours: u64| Some(now - hours * hour);
        let none = json!({});
        assert_eq!(
            reap_action(&vm("Running", true, ago(5), none.clone()), now),
            None
        );
        assert_eq!(
            reap_action(&vm("Running", true, ago(6), none.clone()), now),
            Some(Reap::Delete)
        );
        assert_eq!(
            reap_action(&vm("Running", false, ago(6), none.clone()), now),
            Some(Reap::Stop)
        );
        assert_eq!(
            reap_action(&vm("Frozen", false, ago(6), none.clone()), now),
            Some(Reap::Stop)
        );
        assert_eq!(
            reap_action(&vm("Stopped", false, ago(23), none.clone()), now),
            None
        );
        assert_eq!(
            reap_action(&vm("Stopped", false, ago(24), none.clone()), now),
            Some(Reap::Delete)
        );
        assert_eq!(
            reap_action(&vm("Running", false, ago(30), none.clone()), now),
            Some(Reap::Delete)
        );
        assert_eq!(
            reap_action(&vm("Running", true, None, none.clone()), now),
            None
        );
        assert_eq!(
            reap_action(&vm("Running", true, Some(now + hour), none.clone()), now),
            None
        );
        let custom = json!({IDLE_STOP_KEY: "7200", IDLE_DELETE_KEY: "10800"});
        assert_eq!(
            reap_action(&vm("Running", false, ago(1), custom.clone()), now),
            None
        );
        assert_eq!(
            reap_action(&vm("Running", false, ago(2), custom.clone()), now),
            Some(Reap::Stop)
        );
        assert_eq!(
            reap_action(&vm("Stopped", false, ago(3), custom), now),
            Some(Reap::Delete)
        );
        let long_stop = json!({IDLE_STOP_KEY: "172800"});
        assert_eq!(
            reap_action(&vm("Running", false, ago(30), long_stop), now),
            None
        );
    }

    #[test]
    fn reaper_acts_on_incus_state_and_spares_busy_vms() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("reap");
        let fake = root.join("incus");
        let now = 1_000_000_u64;
        let hours_ago = |hours: u64| (now - hours * 3600).to_string();
        let instances = json!([
            {"name": "fresh", "status": "Running", "ephemeral": true, "config": {LAST_USED_KEY: hours_ago(1)}},
            {"name": "stale", "status": "Running", "ephemeral": true, "config": {LAST_USED_KEY: hours_ago(7)}},
            {"name": "keep", "status": "Running", "ephemeral": false, "config": {LAST_USED_KEY: hours_ago(7)}},
            {"name": "gone", "status": "Stopped", "ephemeral": false, "config": {LAST_USED_KEY: hours_ago(25)}},
            {"name": "busy", "status": "Running", "ephemeral": true, "config": {LAST_USED_KEY: hours_ago(9)}},
            {"name": "legacy", "status": "Running", "ephemeral": true, "config": {}},
            {"name": "--evil", "status": "Running", "ephemeral": true, "config": {LAST_USED_KEY: "0"}}
        ]);
        fs::write(root.join("instances.json"), instances.to_string()).unwrap();
        executable(
            &fake,
            r#"#!/usr/bin/python3
import json, pathlib, sys
here = pathlib.Path(__file__).parent
with (here / "calls").open("a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
a = sys.argv[1:]
if a[0] == "query":
    instances = json.loads((here / "instances.json").read_text())
    if "/instances?" in a[-1]:
        print(json.dumps(instances))
    else:
        name = a[-1].split("/instances/")[1].split("?")[0]
        print(json.dumps(next(i for i in instances if i["name"] == name)))
"#,
        );
        let bridge = test_bridge(&root, &fake);
        bridge
            .uses
            .lock()
            .unwrap()
            .active
            .insert("busy".to_string(), 1);
        let events = bridge.reap(now);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let acted = |verb: &str, name: &str| {
            calls.lines().any(|line| {
                line.starts_with(verb) && line.ends_with(&format!("claude-sandbox:{name}"))
            })
        };
        assert!(acted("delete --force", "stale"));
        assert!(acted("stop --timeout", "keep"));
        assert!(!acted("delete", "keep"));
        assert!(acted("delete --force", "gone"));
        for spared in ["fresh", "busy", "legacy"] {
            assert!(
                !acted("delete", spared) && !acted("stop", spared),
                "{spared}"
            );
        }
        assert!(!calls.contains("--evil"));
        assert!(calls.contains(&format!(
            "config set --project claude-sandbox claude-sandbox:legacy {LAST_USED_KEY}={now}"
        )));
        assert!(calls.lines().any(|line| line.starts_with("config set") && line.contains("claude-sandbox:busy ")));
        assert_eq!(events.len(), 3, "{events:?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn commands_naming_a_vm_record_use() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("touch");
        let fake = root.join("incus");
        executable(
            &fake,
            r#"#!/usr/bin/python3
import pathlib, sys
with pathlib.Path(__file__).with_name("calls").open("a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
"#,
        );
        let bridge = test_bridge(&root, &fake);
        bridge.healthy.store(true, Ordering::Release);
        let request = |args: &[&str]| {
            bridge.handle(Request {
                args: strings(args),
                cwd: None,
            })
        };
        request(&["exec", "web", "--", "true"]);
        request(&["restart", "web"]);
        request(&["list"]);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let touches: Vec<_> = calls
            .lines()
            .filter(|line| line.starts_with("config set") && line.contains(LAST_USED_KEY))
            .collect();
        assert_eq!(touches.len(), 1, "throttled to one write: {calls}");
        assert!(touches[0].contains("claude-sandbox:web "));
        assert!(bridge.uses.lock().unwrap().active.is_empty());

        let claim = bridge.claim_idle("web").unwrap();
        assert!(bridge.claim_idle("web").is_none());
        let refused = request(&["exec", "web", "--", "true"]);
        assert!(
            refused.stderr.contains("being stopped or deleted"),
            "{}",
            refused.stderr
        );
        drop(claim);
        let _use = bridge.begin_use("web").ok().unwrap();
        assert!(bridge.claim_idle("web").is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pipe_runs_argv_after_separator_and_shell_words_otherwise() {
        let parse = |args: &[&str]| parse_args(&strings(args));
        assert_eq!(
            parse(&["pipe", "web", "--", "tar", "-xf", "-"]),
            Ok(VmCommand::Pipe {
                name: "web".to_string(),
                command: strings(&["tar", "-xf", "-"]),
            })
        );
        assert_eq!(
            parse(&[
                "pipe",
                "web",
                "rsync",
                "--server",
                "-logDtpre.iLsfxCIvu",
                ".",
                "/a\\ b/"
            ]),
            Ok(VmCommand::Pipe {
                name: "web".to_string(),
                command: strings(&["sh", "-c", "rsync --server -logDtpre.iLsfxCIvu . /a\\ b/"]),
            })
        );
        for invalid in [
            &["pipe"][..],
            &["pipe", "web"],
            &["pipe", "web", "--"],
            &["pipe", "web", "-l", "root", "true"],
            &["pipe", "--project", "--", "true"],
            &["pipe", "Web", "--", "true"],
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn frames_round_trip_and_reject_oversized_payloads() {
        let mut buffer = Vec::new();
        write_pipe_frame(&mut buffer, FRAME_STDOUT, b"hello").unwrap();
        write_pipe_frame(&mut buffer, FRAME_STDIN_EOF, b"").unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(
            read_pipe_frame(&mut reader).unwrap(),
            Some((FRAME_STDOUT, b"hello".to_vec()))
        );
        assert_eq!(
            read_pipe_frame(&mut reader).unwrap(),
            Some((FRAME_STDIN_EOF, Vec::new()))
        );
        assert_eq!(read_pipe_frame(&mut reader).unwrap(), None);

        let mut oversized = vec![FRAME_STDIN];
        oversized.extend_from_slice(&(PIPE_FRAME_LIMIT as u32 + 1).to_be_bytes());
        assert!(read_pipe_frame(&mut oversized.as_slice()).is_err());
        assert!(read_pipe_frame(&mut &[FRAME_STDIN, 0, 0][..]).is_err());
    }

    fn pipe_test_bridge(label: &str) -> (PathBuf, IncusBridge) {
        let root = temp_dir(label);
        let fake = root.join("incus");
        executable(
            &fake,
            "#!/bin/sh\n\
             [ \"$1\" = exec ] || exit 0\n\
             printf '%s\\n' \"$*\" > \"${0%/*}/exec-args\"\n\
             case \"$*\" in *sleep*) exec /bin/sleep 30;; *flood*) exec /usr/bin/yes;; esac\n\
             /bin/cat\n\
             echo guest-stderr >&2\n\
             exit 7\n",
        );
        let bridge = test_bridge(&root, &fake);
        bridge.healthy.store(true, Ordering::Release);
        (root, bridge)
    }

    fn serve_pipe(bridge: &IncusBridge, args: &[&str]) -> (UnixStream, thread::JoinHandle<i32>) {
        let (client, server) = UnixStream::pair().unwrap();
        let bridge = bridge.clone();
        let args = strings(args);
        let requests = Arc::new(AtomicUsize::new(1));
        let handle = thread::spawn(move || {
            bridge.handle_pipe(
                &args,
                BufReader::new(&server),
                &server,
                RequestSlot(requests),
            )
        });
        (client, handle)
    }

    #[test]
    fn pipe_streams_stdin_and_returns_output_and_exit_code() {
        let (root, bridge) = pipe_test_bridge("pipe");
        let (mut client, handle) = serve_pipe(&bridge, &["pipe", "web", "--", "cat"]);
        write_pipe_frame(&mut client, FRAME_STDIN, b"hello ").unwrap();
        write_pipe_frame(&mut client, FRAME_STDIN, b"guest").unwrap();
        write_pipe_frame(&mut client, FRAME_STDIN_EOF, b"").unwrap();

        let (mut stdout, mut stderr, mut exit) = (Vec::new(), Vec::new(), None);
        while let Some((kind, payload)) = read_pipe_frame(&mut client).unwrap() {
            match kind {
                FRAME_STDOUT => stdout.extend(payload),
                FRAME_STDERR => stderr.extend(payload),
                FRAME_EXIT => exit = Some(i32::from_be_bytes(payload.try_into().unwrap())),
                other => panic!("unexpected frame {other}"),
            }
        }
        assert_eq!(handle.join().unwrap(), 7);
        assert_eq!(exit, Some(7));
        assert_eq!(stdout, b"hello guest");
        assert_eq!(stderr, b"guest-stderr\n");
        let exec_args = fs::read_to_string(root.join("exec-args")).unwrap();
        assert_eq!(
            exec_args,
            "exec -T --project claude-sandbox claude-sandbox:web -- cat\n"
        );
        assert!(bridge.uses.lock().unwrap().active.is_empty());
        assert_eq!(bridge.pipes.load(Ordering::Acquire), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pipe_kills_the_guest_command_when_the_client_goes_away() {
        let (root, bridge) = pipe_test_bridge("pipe-gone");
        let (client, handle) = serve_pipe(&bridge, &["pipe", "web", "--", "sleep", "30"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.join("exec-args").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            bridge.claim_idle("web").is_none(),
            "an open pipe keeps the VM in use"
        );
        let started = Instant::now();
        drop(client);
        let code = handle.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "guest command was not killed"
        );
        assert_eq!(code, 128 + 9);
        assert!(bridge.uses.lock().unwrap().active.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pipe_notices_a_vanished_client_while_guest_stdin_is_full() {
        let (root, bridge) = pipe_test_bridge("pipe-stdin-full");
        let (mut client, handle) = serve_pipe(&bridge, &["pipe", "web", "--", "sleep", "30"]);
        let chunk = vec![0; PIPE_FRAME_LIMIT];
        for _ in 0..3 {
            write_pipe_frame(&mut client, FRAME_STDIN, &chunk).unwrap();
        }
        thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        drop(client);
        assert_eq!(handle.join().unwrap(), 128 + 9);
        assert!(
            started.elapsed() < PIPE_HEARTBEAT_INTERVAL * 3,
            "took {:?}",
            started.elapsed()
        );
        assert_eq!(bridge.pipes.load(Ordering::Acquire), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pipe_shutdown_does_not_wait_for_a_client_that_stopped_reading() {
        let (root, bridge) = pipe_test_bridge("pipe-not-reading");
        let (client, handle) = serve_pipe(&bridge, &["pipe", "web", "--", "flood"]);
        thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        bridge.shutting_down.store(true, Ordering::Release);
        handle.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        assert!(bridge.uses.lock().unwrap().active.is_empty());
        drop(client);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pipe_reports_refusals_as_frames() {
        let (root, bridge) = pipe_test_bridge("pipe-refused");
        let (mut client, handle) = serve_pipe(&bridge, &["pipe", "web"]);
        assert_eq!(handle.join().unwrap(), 1);
        let mut frames = Vec::new();
        while let Some(frame) = read_pipe_frame(&mut client).unwrap() {
            frames.push(frame);
        }
        assert_eq!(
            frames.last(),
            Some(&(FRAME_EXIT, 1i32.to_be_bytes().to_vec()))
        );
        assert!(frames.iter().any(|(kind, text)| *kind == FRAME_STDERR
            && String::from_utf8_lossy(text).contains("usage: vm pipe")));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_deletes_ephemeral_and_stops_persistent_vms() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("cleanup");
        let fake = root.join("incus");
        executable(
            &fake,
            r#"#!/usr/bin/python3
import json, pathlib, sys
with pathlib.Path(__file__).with_name("calls").open("a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
a = sys.argv[1:]
if a[0] == "query":
    print(json.dumps([{"name": "scratch", "ephemeral": True}, {"name": "keep", "ephemeral": False}]))
if a[0] == "stop" and "--timeout" in a:
    raise SystemExit(1)
"#,
        );
        let bridge = test_bridge(&root, &fake);
        let calls = || fs::read_to_string(root.join("calls")).unwrap_or_default();

        bridge.cleanup_instances(false);
        let startup = calls();
        assert!(startup.contains("delete --force --project claude-sandbox claude-sandbox:scratch"));
        assert!(!startup.contains("keep"));

        fs::remove_file(root.join("calls")).unwrap();
        bridge.cleanup_instances(true);
        let exit = calls();
        assert!(exit.contains("delete --force --project claude-sandbox claude-sandbox:scratch"));
        assert!(exit.contains("stop --timeout 30 --project claude-sandbox claude-sandbox:keep"));
        assert!(exit.contains("stop --force --project claude-sandbox claude-sandbox:keep"));
        assert!(!exit.contains("delete --force --project claude-sandbox claude-sandbox:keep"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn eject_removes_only_the_iso_device() {
        if !Path::new("/usr/bin/python3").exists() {
            return;
        }
        let root = temp_dir("eject");
        let fake = root.join("incus");
        executable(
            &fake,
            r#"#!/usr/bin/python3
import pathlib, sys
with pathlib.Path(__file__).with_name("calls").open("a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
if sys.argv[-2] == "claude-sandbox:bare":
    print("Error: Device doesn't exist", file=sys.stderr)
    raise SystemExit(1)
"#,
        );
        let bridge = test_bridge(&root, &fake);
        let response = bridge.eject("inst");
        assert_eq!(response.exit_code, 0);
        assert_eq!(response.stdout, "ejected the ISO from inst\n");
        let response = bridge.eject("bare");
        assert_ne!(response.exit_code, 0);
        assert_eq!(response.stderr, "vm: bare has no ISO attached\n");
        assert_eq!(
            fs::read_to_string(root.join("calls")).unwrap(),
            "config device remove --project claude-sandbox claude-sandbox:inst iso\n\
             config device remove --project claude-sandbox claude-sandbox:bare iso\n"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[derive(Debug)]
    struct ExpectedClient(CertificateDer<'static>);

    impl ClientCertVerifier for ExpectedClient {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            if end_entity.as_ref() == self.0.as_ref() {
                Ok(ClientCertVerified::assertion())
            } else {
                Err(rustls::Error::General(
                    "unexpected client certificate".into(),
                ))
            }
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &algorithms())
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &algorithms())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            algorithms().supported_schemes()
        }
    }

    fn algorithms() -> rustls::crypto::WebPkiSupportedAlgorithms {
        rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms
    }

    fn certificate(pem: &str) -> CertificateDer<'static> {
        CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
    }

    // An in-process Incus HTTPS listener: it creates console operations, echoes
    // data WebSockets, and reports every request and disconnect.
    fn fake_incus(conf_dir: &Path) -> mpsc::Receiver<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // A closed port listed first: the bridge must fail over to the live address.
        let dead_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        fs::write(
            conf_dir.join("config.yml"),
            format!("remotes:\n  claude-sandbox:\n    addr: https://127.0.0.1:{dead_port},https://127.0.0.1:{port}\n    protocol: incus\n"),
        )
        .unwrap();
        fs::create_dir_all(conf_dir.join("servercerts")).unwrap();
        fs::write(conf_dir.join("servercerts/claude-sandbox.crt"), SERVER_CERT).unwrap();
        // A decoy default pair: the remote-specific client certificate must win.
        fs::write(conf_dir.join("client.crt"), SERVER_CERT).unwrap();
        fs::write(conf_dir.join("client.key"), SERVER_KEY).unwrap();
        fs::create_dir_all(conf_dir.join("clientcerts")).unwrap();
        fs::write(conf_dir.join("clientcerts/claude-sandbox.crt"), CLIENT_CERT).unwrap();
        fs::write(conf_dir.join("clientcerts/claude-sandbox.key"), CLIENT_KEY).unwrap();
        let config = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(Arc::new(ExpectedClient(certificate(CLIENT_CERT))))
            .with_single_cert(
                vec![certificate(SERVER_CERT)],
                PrivateKeyDer::from_pem_slice(SERVER_KEY.as_bytes()).unwrap(),
            )
            .unwrap(),
        );
        let (events, received) = mpsc::channel();
        thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let config = Arc::clone(&config);
                let events = events.clone();
                thread::spawn(move || serve_incus(socket, config, events));
            }
        });
        received
    }

    fn serve_incus(socket: TcpStream, config: Arc<ServerConfig>, events: mpsc::Sender<String>) {
        let mut tls = StreamOwned::new(ServerConnection::new(config).unwrap(), socket);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            if tls.read_until(b'\n', &mut head).unwrap_or(0) == 0 {
                return;
            }
        }
        let head = String::from_utf8(head).unwrap();
        let request_line = head.lines().next().unwrap().to_string();
        let header = |name: &str| {
            head.lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or("")
                .trim()
                .to_string()
        };
        if request_line.starts_with("POST ") {
            let mut body = vec![0; header("Content-Length:").parse().unwrap()];
            tls.read_exact(&mut body).unwrap();
            let _ = events.send(format!(
                "{request_line} {}",
                String::from_utf8(body).unwrap()
            ));
            let response = r#"{"type":"async","status_code":100,"operation":"/1.0/operations/op-1","metadata":{"id":"op-1","metadata":{"fds":{"control":"c0","0":"d0"}}}}"#;
            let (first, second) = response.split_at(40);
            // Chunked, as Go's net/http may send it.
            write!(
                tls,
                "HTTP/1.1 202 Accepted\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{first}\r\n{:x}\r\n{second}\r\n0\r\n\r\n",
                first.len(),
                second.len()
            )
            .unwrap();
            let _ = tls.flush();
            return;
        }
        let channel = match request_line.as_str() {
            "GET /1.0/operations/op-1/websocket?secret=c0 HTTP/1.1" => "control",
            "GET /1.0/operations/op-1/websocket?secret=d0 HTTP/1.1" => "data",
            _ => panic!("unexpected request: {request_line}"),
        };
        let accept = crate::websocket::accept_key(&header("Sec-WebSocket-Key:"));
        write!(
            tls,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .unwrap();
        if channel == "data" {
            write_frame(&mut tls, Opcode::Ping, b"hb").unwrap();
        }
        let _ = tls.flush();
        let _ = events.send(format!("{channel} open"));
        // read_frame rejects unmasked frames, so this also checks client masking.
        while let Ok(frame) = read_frame(&mut tls) {
            match frame.opcode {
                Opcode::Binary => {
                    write_frame(&mut tls, Opcode::Binary, &frame.payload).unwrap();
                    let _ = tls.flush();
                }
                Opcode::Pong => {
                    let _ = events.send(format!("{channel} pong"));
                }
                Opcode::Close => break,
                _ => {}
            }
        }
        let _ = events.send(format!("{channel} closed"));
    }

    #[test]
    fn spice_relay_echoes_through_incus_websockets() {
        let root = temp_dir("spice-relay");
        let fake = root.join("incus");
        executable(&fake, "#!/bin/sh\nexit 2\n");
        let bridge = test_bridge(&root, &fake);
        let events = fake_incus(&bridge.conf_dir);
        let next = || events.recv_timeout(Duration::from_secs(5)).unwrap();

        bridge.start_relay("test").unwrap();
        let request = next();
        let (request_line, body) = request.split_once(" HTTP/1.1 ").unwrap();
        assert_eq!(
            request_line,
            "POST /1.0/instances/test/console?project=claude-sandbox"
        );
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["type"], "vga");
        assert_eq!(body["force"], true);
        assert_eq!(next(), "control open");

        let socket = root.join("runtime/vm-test.spice");
        assert_eq!(
            fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(b"hello").unwrap();
        let mut echoed = [0_u8; 5];
        stream.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"hello");
        assert_eq!(next(), "data open");
        assert_eq!(next(), "data pong");

        bridge.stop_relay("test");
        let mut closed = [next(), next()];
        closed.sort();
        assert_eq!(closed, ["control closed", "data closed"]);
        assert!(!socket.exists());

        let mut expiring_bridge = bridge.clone();
        expiring_bridge.relay_idle_timeout = Duration::from_millis(200);
        expiring_bridge.start_relay("idle").unwrap();
        next();
        assert_eq!(next(), "control open");
        assert_eq!(next(), "control closed");
        let idle_socket = root.join("runtime/vm-idle.spice");
        let deadline = Instant::now() + Duration::from_secs(2);
        while idle_socket.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(!idle_socket.exists());
        assert!(!expiring_bridge.relays.lock().unwrap().contains_key("idle"));
        let _ = fs::remove_dir_all(root);
    }
}
