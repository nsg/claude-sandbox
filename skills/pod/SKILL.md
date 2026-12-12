---
name: pod
description: Rent short-lived GPU or CPU machines on Runpod with the `pod` command — launch, log in over SSH, copy files, forward ports, renew the lease, delete. Only for projects where the user has authorized pods, since data leaves the user's machine; prefer a local VM (`vm` skill) whenever it can do the job. Load before using the `pod` command, or when a task needs a GPU, CUDA, or more compute than the sandbox or a VM can give.
---

# Runpod Pods

The `pod` command asks a host-side bridge to rent containers ("pods") on the
user's Runpod account. The sandbox never holds the Runpod API key. `pod help`
prints the authoritative command list.

**Pods cost the user real money for as long as they exist.** Launch one only
when the task needs it, pick the cheapest hardware that does the job, and
delete it the moment you are done.

## Before you use a pod

Pods are for specific projects where the user has authorized them. They are not
a general-purpose tool. Settle both questions below before every launch.

**1. Would a virtual machine do the same job? Then use the VM.** A VM from the
`vm` command is free, runs on the user's own hardware, and keeps the data
there. Turn to a pod only for what the sandbox and a VM cannot give, such as a
GPU or far more compute. If `vm` is off in this sandbox, ask the user to
relaunch with `claude-sandbox --vm`; that is not a reason to rent a pod.

**2. Has the user authorized it?** A pod is someone else's computer. Everything
sent to it leaves the user's machine: source code, data, prompts, file names.

- Do not use pods until the user has specifically authorized them for this
  project or task. The only exception is when you are certain both that nothing
  about the job is private and that the user has already agreed to this data
  being uploaded. If you have any doubt, you are not certain: ask.
- Authorization is the user saying so, in the conversation or in the project's
  own instructions. A sandbox launched with `--pod`, a working `pod status`, or
  a task that would go faster on a GPU is not authorization.
- When you ask, say what you would upload, what the pod is for, roughly what it
  will cost, and why a VM will not do. Then wait for the answer.
- Authorization covers what was asked for. Ask again before uploading other
  data or using pods for another purpose.
- Without it, do not launch a pod. Do the work locally, or tell the user what
  cannot be done without one.

## Check availability first

```bash
pod status
```

- "not launched with `--pod`" — the feature is off for this sandbox. Tell the
  user to relaunch with `claude-sandbox --pod`; nothing inside the container
  can enable it.
- A FAIL line — the host setup is incomplete. Relay the line to the user as
  written. Once they have fixed it, `pod status` passes without a relaunch.
- The last line shows the limits in force: pods at once and dollars per hour,
  both counted across all of the user's sandboxes, and the maximum lifetime.
  Only the user can change them. If a launch is refused because of one, delete
  a pod you no longer need or ask; do not retry.

## The lease

This is the rule that shapes everything else:

- A pod has a **10-minute lease** from the moment it is ready.
- `pod ssh` and `pod cp` reset it to 10 minutes **when they start**. A session
  that stays open does not. `pod info` and `pod list` do not either.
- `pod renew NAME --for 45m` extends it, up to 1 hour from now at a time.
- **When the lease ends the pod is deleted, with everything on it**, even in
  the middle of a command. There is no stop, no undelete and no volume.
- No pod outlives the maximum lifetime (8 hours by default), whatever its
  lease. Plan long jobs around that: checkpoint and copy results out.

So before any command that may run longer than a few minutes, renew first:

```bash
pod renew train --for 1h
pod ssh train 'cd /root/job && nohup python train.py > log 2>&1 < /dev/null &'
```

Check on the job with short `pod ssh` calls and renew again while it still
runs. If you will not be back before the lease ends, let the pod go rather than
holding it idle, and never keep renewing a pod "in case it is useful later".

## Launch

```bash
pod gpus                                   # in-stock GPU types, cheapest first
pod cpus                                   # CPU-only types
pod launch train --gpu "RTX 4090"
pod launch train --gpu A40 --gpu-count 2 --disk 200
pod launch build --cpu cpu5c --vcpus 16 --disk 100
```

- `pod launch` returns when the pod accepts logins. The default image takes
  about half a minute; a large image several. Run it in the background, or with
  a generous timeout. If the command is interrupted the launch continues;
  `pod wait NAME` picks up the wait. A pod that is not ready within 15 minutes
  is deleted.
- Stock changes by the minute, and a type listed as in stock can still fail to
  launch. Try again or take the next type.
- The default image is `runpod/base`, a small Ubuntu with Python, `uv`, `tmux`
  and `rsync`. On a GPU pod the NVIDIA driver is there, and `pip install torch`
  brings its own CUDA libraries.
- For PyTorch ready to use, take a `runpod/pytorch` image. Its tag names the
  CUDA version (`cu1331` is 13.3); pass `--min-cuda` with that major version so
  the pod lands on a machine whose driver is new enough:

  ```bash
  pod launch train --gpu "RTX 2000 Ada" --disk 40 --min-cuda 13.0 \
    --image runpod/pytorch:3.1.0-cu1331-torch2130-ubuntu2404
  ```

- Any public image works if it runs an SSH server on port 22 that accepts the
  key in `$PUBLIC_KEY`, as the `runpod/` images do.
- The disk defaults to 20 GB and is 5-500 GB. CPU types allow 10 or 15 GB per
  vCPU, so a larger disk needs more vCPUs.

## Work in the pod

```bash
pod ssh train nvidia-smi                          # run a command, keeps its exit code
pod ssh train 'cd /root/src && make -j'           # quote shell syntax
pod ssh train                                     # interactive shell (use `wrap`)
pod cp ./src train:/root/                         # copy in, directories included
pod cp train:/root/out/model.safetensors ./out/   # copy results out
tar -C src -cf - --exclude=.git . | pod ssh train tar -C /root/src -xf -
pod ssh train -N -L 8888:localhost:8888           # reach a port in the pod
```

- No port of the pod is open to the internet except SSH. To use a web server or
  API in it, forward the port with `-L` as above and connect to `localhost`.
  The forward is one open session: it does not keep the lease, so renew.
- Options after the name go to the real `ssh` client. Plain `ssh` and `scp` in
  the sandbox are not this: `ssh` there only does Git fetches.
- For `rsync -e 'pod ssh'`, install `rsync` in the sandbox first.
- Background a process with `nohup ... > log 2>&1 < /dev/null &`, with all three
  streams redirected, or the `pod ssh` call hangs until it exits.
- If a connection drops, run `pod info NAME`: it says whether the pod still
  exists and, if not, why it was deleted.

The machine belongs to a cloud provider and the pod is deleted without notice
when its lease ends:

- Send only what the job needs and the user has authorized. Always leave out
  `.claude-sandbox` and credentials.
- Copy results out as they are produced, not at the end.
- Treat what comes back from a pod that ran untrusted code as untrusted.

## Clean up

```bash
pod list            # what is running, what it costs, what time is left
pod delete train
```

Delete a pod as soon as its results are copied out. The lease is a backstop for
mistakes, not a cleanup plan. When you report back to the user, mention the
pods you used and roughly what they cost (`pod list` and `pod delete` show it).
