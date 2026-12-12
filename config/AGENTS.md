# Global Instructions

## Skills

- Always load the relevant skill before starting work — e.g., the rust skill before writing Rust code.

## Git

- You MUST load the `git` skill before any git operation that writes — staging, committing, pushing, rewriting history. Reading (`status`, `diff`, `log`) needs no skill.

## GitHub Disclosure

- The `gh` proxy appends an agent disclosure footer, marked `<!-- agent-disclosure -->`, to the body of every issue, pull request and comment you write through `gh`, unless the launch turned it off. Never write a disclosure or signature of your own, and when editing a body that already carries the marker, keep the marker and its footer as they are.

## Deployment

- Do not add deployment configuration (Kubernetes manifests, Helm charts, or similar) to project repositories. Definitions that build artifacts, such as Dockerfiles, remain in scope.

## GUI Apps / Virtual Display

- A virtual X display runs on `DISPLAY=:99` — GUI apps work without a physical screen. Launch applications normally; use `wmctrl`, `xdotool`, `scrot`, and `gui-tree` to manage windows, provide input, capture screenshots, and inspect controls. Load the `gui` skill before testing GUI apps.

## Wrapped Terminal Sessions

- The `wrap` commands run and drive interactive terminal programs (TUIs, REPLs, other agents) in named tmux sessions. Load the `wrap` skill before using them.

## Container Images

- Build OCI images with `buildah build`, which takes `docker build` arguments; there is no Docker, Podman, or other container runtime in the sandbox. Load the `container-images` skill before building an image.

## Virtual Machines

- The `vm` command creates and drives real virtual machines through the host's Incus when the sandbox was launched with `--vm`. Load the `vm` skill before using it.

## Cloud Pods

- The `pod` command rents short-lived GPU and CPU machines on the user's Runpod account when the sandbox was launched with `--pod`. Pods cost money: load the `pod` skill before using it, and delete each pod as soon as you are done with it.

## The Sandbox

- Every instance runs in its own container, sharing the agent config in `$HOME` while seeing its own project as `/workspace`. Nothing at runtime tells the instances apart.
- Per-instance state goes in `/workspace/.claude-sandbox` — not `$HOME`, not `/tmp`. For complex processing, write reusable scripts to `/workspace/.claude-sandbox/tools/` and check there for existing ones first.
