//! Host-side bridge behind the sandbox's `pod` command: short-lived Runpod pods.
//!
//! Every pod is leased. Runpod holds the lease as the pod's `stopAt`, so a pod
//! stops even when this process, the host or its network is gone; the bridge
//! deletes it once the lease ends. A pod has no volume, so a stopped one holds
//! nothing and bills nothing.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{env, process, thread};

use crate::git_proxy::random_hex_bytes;
use crate::logging::{format_timestamp, log_line};
use crate::runpod::{self, Client, Cpu, Error, Gpu, Pod, SshEndpoint};
use crate::vm_proxy::{
    RequestSlot, canonicalize_for_comparison, escape_log, executable_in, one_line, parse_duration,
    paths_overlap, required_value, reserve_connection, truncate_log, unix_now, validate_name,
};
use crate::{proxy_log, proxy_socket};

/// Every pod the bridge creates is named `claude-sandbox-SESSION-NAME`. Pods
/// without the prefix are the user's own and are never touched.
const POD_PREFIX: &str = "claude-sandbox-";
/// Where the runtime directory is mounted inside the sandbox.
const CONTAINER_RUNTIME_DIR: &str = "/run/claude-sandbox";
const DOCS: &str = "https://nsg.github.io/claude-sandbox/pod.html#one-time-setup";

pub(crate) const DEFAULT_MAX_COUNT: usize = 6;
pub(crate) const DEFAULT_MAX_HOURLY: f64 = 5.0;
pub(crate) const DEFAULT_MAX_LIFETIME: u64 = 8 * 3600;

const LEASE: u64 = 10 * 60;
const MAX_RENEWAL: u64 = 3600;
/// Moving the lease by less than this is not worth a request. It also keeps a
/// client that logs in or renews in a loop from using up the request quota.
const LEASE_SLACK: u64 = 30;
const BOOT_LIMIT: u64 = 15 * 60;
/// How long a started container gets to bring up its SSH server.
const SSH_LIMIT: u64 = 3 * 60;
const DEFAULT_IMAGE: &str = "runpod/base:3.1.0-ubuntu2404";
const DEFAULT_DISK: u32 = 20;
const DISK_RANGE: std::ops::RangeInclusive<u32> = 5..=500;
const DEFAULT_VCPUS: u32 = 2;
/// Allowance for rounding when comparing dollar rates.
const RATE_EPSILON: f64 = 0.0005;

const REAP_INTERVAL: Duration = Duration::from_secs(10);
const SYNC_INTERVAL: Duration = Duration::from_secs(60);
const PORTAL_CACHE: Duration = Duration::from_secs(10);
/// Commands a minute that ask Runpod for information, each up to four
/// requests of the 180 a minute that leases and deletions need as well.
const MAX_QUERIES: usize = 20;
/// Attempts, seconds apart, to see a create in the account's list of pods.
const SETTLE_ATTEMPTS: usize = 5;
const WAIT_SLICE: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REQUESTS: usize = 32;
const ENDED_LIMIT: usize = 64;

const HELP: &str = "pod - short-lived Runpod cloud pods\n\
\n\
Usage:\n\
  pod help\n\
  pod status              check the setup and show the limits in force\n\
  pod gpus [--all]        GPU types with price and stock (--all: also out of stock)\n\
  pod cpus                CPU types with price and stock\n\
  pod list [--json]\n\
  pod info NAME [--json]\n\
  pod launch NAME (--gpu TYPE [--gpu-count N] | --cpu TYPE [--vcpus N]) [--image IMAGE] [--disk GB] [--min-cuda VERSION]\n\
  pod wait NAME           wait until a launched pod accepts logins\n\
  pod ssh NAME [SSH-OPTION...] [COMMAND...]\n\
  pod cp SOURCE... TARGET copy files; NAME:PATH is a path in the pod\n\
  pod renew NAME [--for DURATION]\n\
  pod delete NAME\n\
\n\
Pods cost money while they exist. Delete one as soon as you are done with it.\n\
Every pod has a lease of 10 minutes from when it is ready. `pod ssh` and `pod cp`\n\
reset it to 10 minutes when they start; a session that stays open does not.\n\
For longer work run `pod renew NAME --for 45m` (up to 1h at a time). When the lease\n\
ends the pod is deleted with everything on it, open sessions included, and no pod\n\
outlives the maximum lifetime `pod status` shows.\n";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Pods at once, across every sandbox using the Runpod account.
    pub max_count: usize,
    /// Dollars per hour for those pods together.
    pub max_hourly: f64,
    /// Seconds from creation after which a pod is deleted whatever its use.
    pub max_lifetime: u64,
}

#[derive(Deserialize)]
struct Request {
    args: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Response {
    exit_code: i32,
    stdout: String,
    stderr: String,
    /// The answer is not final; the client asks again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    retry: bool,
}

impl Response {
    fn ok(stdout: impl Into<String>) -> Self {
        Self {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
            retry: false,
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("pod: {}\n", message.into()),
            retry: false,
        }
    }
}

impl From<Result<String, String>> for Response {
    fn from(result: Result<String, String>) -> Self {
        match result {
            Ok(stdout) => Response::ok(stdout),
            Err(message) => Response::error(message),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Hardware {
    Gpu { kind: String, count: u32 },
    Cpu { kind: String, vcpus: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LaunchOptions {
    name: String,
    hardware: Hardware,
    image: String,
    disk: u32,
    min_cuda: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum PodCommand {
    Help,
    Status,
    Gpus { all: bool },
    Cpus,
    List { json: bool },
    Info { name: String, json: bool },
    Launch(LaunchOptions),
    Wait { name: String },
    Connect { name: String },
    Renew { name: String, seconds: u64 },
    Delete { name: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Starting,
    Ready,
    /// Being deleted, for this reason. Kept until Runpod confirms.
    Ending(String),
}

#[derive(Clone)]
struct Record {
    /// None while the create request is in flight.
    id: Option<String>,
    hardware: String,
    image: String,
    rate: f64,
    created: u64,
    /// When the lease (or, while starting, the boot allowance) runs out.
    expires: u64,
    /// When the pod is deleted whatever its lease.
    ends: u64,
    phase: Phase,
    /// Held while the lease is changed, so that changes reach Runpod in order.
    renewing: Arc<Mutex<()>>,
}

impl Record {
    fn is(&self, id: &str) -> bool {
        self.id.as_deref() == Some(id)
    }

    fn cost_so_far(&self, now: u64) -> f64 {
        self.rate * now.saturating_sub(self.created) as f64 / 3600.0
    }

    fn status(&self) -> &'static str {
        match self.phase {
            Phase::Starting => "starting",
            Phase::Ready => "ready",
            Phase::Ending(_) => "deleting",
        }
    }
}

struct Ended {
    at: u64,
    reason: String,
}

#[derive(Default)]
struct State {
    pods: BTreeMap<String, Record>,
    ended: BTreeMap<String, Ended>,
}

/// This bridge's identity among the pods on the account. The session file
/// stays locked while the bridge lives, so another bridge on this host can
/// tell the pods of a running sandbox from ones that were left behind.
struct Session {
    id: String,
    file: PathBuf,
    _lock: File,
}

struct PodBridge {
    api: Client,
    private_dir: PathBuf,
    workspace_root: PathBuf,
    runtime_dir: PathBuf,
    limits: Limits,
    session: Session,
    state: Mutex<State>,
    queries: Mutex<VecDeque<Instant>>,
    sync_now: AtomicBool,
    /// A create went unanswered, so its pod may still appear.
    unsettled: AtomicBool,
    shutting_down: AtomicBool,
}

impl PodBridge {
    fn new(
        api_url: &str,
        home: &Path,
        workspace_root: &Path,
        runtime_dir: &Path,
        limits: Limits,
    ) -> Result<Self, String> {
        let private_dir = private_dir(home);
        Ok(Self {
            api: Client::new(api_url, &key_file(home))?,
            session: open_session(&private_dir.join("sessions"))?,
            private_dir,
            workspace_root: workspace_root.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
            limits,
            state: Mutex::new(State::default()),
            queries: Mutex::default(),
            sync_now: AtomicBool::new(true),
            unsettled: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("pod state lock poisoned")
    }

    fn own_prefix(&self) -> String {
        format!("{POD_PREFIX}{}-", self.session.id)
    }

    fn handle(self: &Arc<Self>, args: &[String]) -> Response {
        let command = match parse_args(args) {
            Ok(command) => command,
            Err(error) => return Response::error(error),
        };
        let queries = matches!(
            command,
            PodCommand::Status | PodCommand::Gpus { .. } | PodCommand::Cpus | PodCommand::Launch(_)
        );
        if queries && !self.reserve_query(Instant::now()) {
            return Response::error(
                "too many requests to Runpod in the last minute; wait a minute and try again",
            );
        }
        match command {
            PodCommand::Help => Response::ok(HELP),
            PodCommand::Status => self.status(),
            PodCommand::Gpus { all } => self.gpus(all).into(),
            PodCommand::Cpus => self.cpus().into(),
            PodCommand::List { json } => Response::ok(self.list(json, unix_now())),
            PodCommand::Info { name, json } => self.info(&name, json, unix_now()).into(),
            PodCommand::Launch(options) => self.launch(&options),
            PodCommand::Wait { name } => self.wait(&name),
            PodCommand::Connect { name } => self.connect(&name),
            PodCommand::Renew { name, seconds } => self.renew(&name, seconds).into(),
            PodCommand::Delete { name } => self.delete(&name).into(),
        }
    }

    fn reserve_query(&self, now: Instant) -> bool {
        let mut queries = self.queries.lock().expect("query lock poisoned");
        while queries
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            queries.pop_front();
        }
        let free = queries.len() < MAX_QUERIES;
        if free {
            queries.push_back(now);
        }
        free
    }

    fn status(&self) -> Response {
        let mut lines = local_checks(&self.private_dir, &self.workspace_root, self.api.key());
        if lines.iter().all(|line| !line.starts_with("FAIL ")) {
            lines.extend(self.account_checks());
        }
        let healthy = lines.iter().all(|line| !line.starts_with("FAIL "));
        lines.push(String::new());
        lines.push(format!(
            "Limits, set by the user on the host: at most {} at a time, {}/hour for all pods together, and {} per pod.",
            self.limits.max_count,
            dollars(self.limits.max_hourly),
            span(self.limits.max_lifetime)
        ));
        Response {
            exit_code: i32::from(!healthy),
            ..Response::ok(lines.join("\n") + "\n")
        }
    }

    fn account_checks(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match self.api.pods() {
            Ok(pods) => {
                lines.push("OK   Runpod accepts the key, and it can read pods".to_string());
                let (count, hourly) = in_use(&pods);
                lines.push(format!(
                    "OK   {count} sandbox pods on the account, {}/hour",
                    dollars(hourly)
                ));
            }
            Err(error) => {
                lines.push(format!(
                    "FAIL could not list pods: {error}; the key needs the pods:read scope (see {DOCS})"
                ));
                return lines;
            }
        }
        lines.push(match self.api.can_write_pods() {
            Ok(true) => "OK   The key can create and delete pods".to_string(),
            Ok(false) => format!("FAIL the key lacks the pods:write scope (see {DOCS})"),
            Err(error) => format!("FAIL could not check pod write access: {error}"),
        });
        lines.push(match self.api.cpus() {
            Ok(_) => "OK   The key can read prices and stock".to_string(),
            Err(error) => {
                format!(
                    "FAIL could not read the catalog: {error}; the key needs the catalog:read scope (see {DOCS})"
                )
            }
        });
        lines
    }

    fn gpus(&self, all: bool) -> Result<String, String> {
        self.require_setup()?;
        let mut gpus = self.api.gpus().map_err(|error| error.to_string())?;
        gpus.retain(|gpu| {
            gpu.secure && gpu.price.secure > 0.0 && (all || in_stock(&gpu.availability))
        });
        gpus.sort_by(|a, b| a.price.secure.total_cmp(&b.price.secure));
        let mut rows = vec![row(["TYPE", "VRAM", "$/HOUR", "STOCK"])];
        rows.extend(gpus.iter().map(|gpu| {
            vec![
                gpu.name.clone(),
                format!("{} GB", gpu.memory),
                format!("{:.2}", gpu.price.secure),
                stock(&gpu.availability),
            ]
        }));
        Ok(table(&rows)
            + &format!(
                "\nPrices are per GPU. All pods together may cost at most {}/hour.\n",
                dollars(self.limits.max_hourly)
            ))
    }

    fn cpus(&self) -> Result<String, String> {
        self.require_setup()?;
        let mut cpus = self.api.cpus().map_err(|error| error.to_string())?;
        cpus.sort_by(|a, b| a.price.secure_per_vcpu.total_cmp(&b.price.secure_per_vcpu));
        let mut rows = vec![row([
            "TYPE",
            "KIND",
            "VCPUS",
            "RAM/VCPU",
            "MAX DISK/VCPU",
            "$/VCPU/HOUR",
            "STOCK",
        ])];
        rows.extend(cpus.iter().map(|cpu| {
            vec![
                cpu.id.clone(),
                cpu.name.clone(),
                format!("{}-{}", cpu.vcpu.min, cpu.vcpu.max),
                format!("{} GB", cpu.ram_gb_per_vcpu),
                format!("{} GB", cpu.max_container_disk_gb_per_vcpu),
                format!("{:.3}", cpu.price.secure_per_vcpu),
                stock(&cpu.availability),
            ]
        }));
        Ok(table(&rows))
    }

    fn list(&self, as_json: bool, now: u64) -> String {
        let state = self.state();
        if as_json {
            let pods = state
                .pods
                .iter()
                .map(|(name, record)| summary(name, record, now))
                .collect::<Vec<_>>();
            return pretty(&Value::Array(pods));
        }
        if state.pods.is_empty() {
            return "No pods.\n".to_string();
        }
        let mut rows = vec![row([
            "NAME",
            "HARDWARE",
            "STATUS",
            "$/HOUR",
            "COST SO FAR",
            "LEASE LEFT",
            "LIFETIME LEFT",
        ])];
        rows.extend(state.pods.iter().map(|(name, record)| {
            vec![
                name.clone(),
                record.hardware.clone(),
                record.status().to_string(),
                format!("{:.2}", record.rate),
                dollars(record.cost_so_far(now)),
                match record.phase {
                    Phase::Ready => span(record.expires.saturating_sub(now)),
                    _ => "-".to_string(),
                },
                span(record.ends.saturating_sub(now)),
            ]
        }));
        table(&rows)
    }

    fn info(&self, name: &str, as_json: bool, now: u64) -> Result<String, String> {
        let state = self.state();
        let record = state.pods.get(name).ok_or_else(|| missing(&state, name))?;
        if as_json {
            return Ok(pretty(&summary(name, record, now)));
        }
        let mut text = format!(
            "Name:      {name}\n\
             Status:    {}\n\
             Hardware:  {}\n\
             Image:     {}\n\
             Cost:      {}/hour, about {} so far\n",
            record.status(),
            record.hardware,
            record.image,
            dollars(record.rate),
            dollars(record.cost_so_far(now)),
        );
        let left = |at: u64| format!("{} left ({})", span(at.saturating_sub(now)), clock(at));
        match &record.phase {
            Phase::Starting => text += &format!("Boot time: {}\n", left(record.expires)),
            Phase::Ready => text += &format!("Lease:     {}\n", left(record.expires)),
            Phase::Ending(reason) => text += &format!("Ending:    {reason}\n"),
        }
        text += &format!("Lifetime:  {}\n", left(record.ends));
        Ok(text)
    }

    /// The local part of `pod status`, which every command that reaches
    /// Runpod depends on.
    fn require_setup(&self) -> Result<(), String> {
        let failures = local_checks(&self.private_dir, &self.workspace_root, self.api.key())
            .into_iter()
            .filter(|line| line.starts_with("FAIL "))
            .collect::<Vec<_>>();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "the Runpod setup is incomplete; ask the user to fix it on the host:\n{}",
                failures.join("\n")
            ))
        }
    }

    fn launch(self: &Arc<Self>, options: &LaunchOptions) -> Response {
        match self.create(options) {
            Ok(message) => {
                let bridge = Arc::clone(self);
                let name = options.name.clone();
                thread::spawn(move || bridge.bring_up(&name));
                Response::ok(message)
            }
            Err(error) => Response::error(error),
        }
    }

    /// Creates the pod on Runpod. Checking the limits and creating happen
    /// under a lock shared by all sandboxes on this host.
    fn create(&self, options: &LaunchOptions) -> Result<String, String> {
        self.require_setup()?;
        if self.state().pods.contains_key(&options.name) {
            return Err(format!("a pod named '{}' already exists", options.name));
        }
        let (compute, hardware, price) = self.resolve(options)?;

        let host_lock = private_file(&self.private_dir.join("launch.lock"))?;
        host_lock
            .lock()
            .map_err(|error| format!("could not take the launch lock: {error}"))?;
        let pods = self.api.pods().map_err(|error| error.to_string())?;
        check_limits(&self.limits, &pods, price)?;

        let now = unix_now();
        let ends = now + self.limits.max_lifetime;
        let expires = (now + BOOT_LIMIT).min(ends);
        {
            let mut state = self.state();
            // Set under the state lock, so cleanup sees this pod or this
            // launch sees the shutdown.
            if self.shutting_down.load(Ordering::Acquire) {
                return Err("the sandbox is shutting down".to_string());
            }
            if state.pods.contains_key(&options.name) {
                return Err(format!("a pod named '{}' already exists", options.name));
            }
            state.ended.remove(&options.name);
            state.pods.insert(
                options.name.clone(),
                Record {
                    id: None,
                    hardware: hardware.clone(),
                    image: options.image.clone(),
                    rate: price,
                    created: now,
                    expires,
                    ends,
                    phase: Phase::Starting,
                    renewing: Arc::default(),
                },
            );
        }

        let created = self.generate_key(&options.name).and_then(|public_key| {
            let mut body = json!({
                "name": format!("{}{}", self.own_prefix(), options.name),
                "image": options.image,
                "cloud": "SECURE",
                "disk": options.disk,
                "ports": ["22/tcp"],
                "env": { "PUBLIC_KEY": public_key },
                "startSsh": true,
                "stopAt": format_timestamp(expires),
                "restarts": { "policy": "NEVER", "terminateOnExit": true },
            });
            let (field, value) = compute;
            body[field] = value;
            self.api.create_pod(body).map_err(|error| {
                if error.is_unanswered() {
                    self.settle_unanswered(&options.name);
                }
                launch_error(&error, &options.hardware)
            })
        });
        let pod = match created {
            Ok(pod) => pod,
            Err(error) => {
                self.state().pods.remove(&options.name);
                self.remove_files(&options.name);
                self.sync_now.store(true, Ordering::Release);
                return Err(error);
            }
        };

        let rate = pod.cost.unwrap_or(price);
        if let Some(record) = self.state().pods.get_mut(&options.name) {
            record.id = Some(pod.id.clone());
            record.rate = rate;
        }
        // The catalog price is a list price; what counts is what Runpod bills.
        if let Err(error) = check_limits(&self.limits, &pods, rate) {
            let _ = self.end(&options.name, &pod.id, &error);
            return Err(error);
        }
        if self.shutting_down.load(Ordering::Acquire) {
            let _ = self.end(&options.name, &pod.id, "the sandbox is shutting down");
            return Err("the sandbox is shutting down".to_string());
        }
        // The next launch, of any sandbox, must see this pod when it checks
        // the limits, so the lock is kept until the account lists it.
        self.find_listed(|listed| listed.id == pod.id);
        Ok(format!(
            "Launched {}: {hardware}, {}/hour. Waiting for it to accept logins.\n",
            options.name,
            dollars(rate)
        ))
    }

    fn find_listed(&self, wanted: impl Fn(&Pod) -> bool) -> Option<Pod> {
        (0..SETTLE_ATTEMPTS).find_map(|attempt| {
            if attempt > 0 {
                thread::sleep(Duration::from_secs(2));
            }
            self.api.pods().ok()?.into_iter().find(&wanted)
        })
    }

    /// Deletes the pod of a create that got no answer, if there is one. Should
    /// it appear later still, the next sync deletes it, as no record claims it.
    fn settle_unanswered(&self, name: &str) {
        let full_name = format!("{}{name}", self.own_prefix());
        let deleted = self
            .find_listed(|pod| pod.name == full_name)
            .is_some_and(|pod| self.api.delete_pod(&pod.id).is_ok());
        if !deleted {
            self.unsettled.store(true, Ordering::Release);
        }
    }

    /// The request fragment, description and hourly price for the hardware.
    fn resolve(
        &self,
        options: &LaunchOptions,
    ) -> Result<((&'static str, Value), String, f64), String> {
        match &options.hardware {
            Hardware::Gpu { kind, count } => {
                let gpus = self.api.gpus().map_err(|error| error.to_string())?;
                let gpu = find_gpu(&gpus, kind)?;
                if *count > gpu.max_count.secure {
                    return Err(format!(
                        "a pod can have at most {} of {}",
                        gpu.max_count.secure, gpu.name
                    ));
                }
                let mut compute = json!({ "id": gpu.id, "count": count });
                if let Some(version) = &options.min_cuda {
                    compute["minCudaVersion"] = json!(version);
                }
                Ok((
                    ("gpu", compute),
                    format!("{count}x {}", gpu.name),
                    gpu.price.secure * f64::from(*count),
                ))
            }
            Hardware::Cpu { kind, vcpus } => {
                let cpus = self.api.cpus().map_err(|error| error.to_string())?;
                let cpu = find_cpu(&cpus, kind)?;
                if !(cpu.vcpu.min..=cpu.vcpu.max).contains(vcpus) || !vcpus.is_power_of_two() {
                    return Err(format!(
                        "--vcpus for {} must be a power of two from {} through {}",
                        cpu.id, cpu.vcpu.min, cpu.vcpu.max
                    ));
                }
                let max_disk = vcpus * cpu.max_container_disk_gb_per_vcpu;
                if options.disk > max_disk {
                    return Err(format!(
                        "{} with {vcpus} vCPUs allows at most {max_disk} GB of disk; use fewer GB or more vCPUs",
                        cpu.id
                    ));
                }
                Ok((
                    ("cpu", json!({ "id": cpu.id, "vcpuCount": vcpus })),
                    format!("{} {vcpus} vCPU", cpu.id),
                    cpu.price.secure_per_vcpu * f64::from(*vcpus),
                ))
            }
        }
    }

    /// Waits for a created pod to accept logins and then starts its lease.
    /// A pod that never gets there is deleted.
    fn bring_up(&self, name: &str) {
        let started = Instant::now();
        let mut container_up: Option<Instant> = None;
        while let Some(id) = self.starting_pod(name) {
            let attempt = self.try_login(name, &id);
            match attempt {
                Login::Ready => {
                    if self.start_lease(name, &id) {
                        return;
                    }
                }
                Login::Gone => {
                    let _ = self.end(
                        name,
                        &id,
                        "its container exited or it was removed while starting; check the image name and that the image runs an SSH server",
                    );
                    return;
                }
                Login::ContainerUp
                    if container_up.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_secs(SSH_LIMIT) =>
                {
                    let _ = self.end(
                        name,
                        &id,
                        "its container is running but does not accept SSH logins; the image must run an SSH server on port 22 that accepts the key in $PUBLIC_KEY, as the runpod/ images do",
                    );
                    return;
                }
                Login::ContainerUp | Login::NotYet => {}
            }
            // Six pods starting at once must stay within the account's
            // request quota, so poll less often once a pod is clearly slow.
            thread::sleep(if started.elapsed() < Duration::from_secs(30) {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(8)
            });
        }
    }

    fn starting_pod(&self, name: &str) -> Option<String> {
        self.state()
            .pods
            .get(name)
            .filter(|record| record.phase == Phase::Starting)
            .and_then(|record| record.id.clone())
    }

    fn try_login(&self, name: &str, id: &str) -> Login {
        let pod = match self.api.pod(id) {
            Ok(pod) if pod.is_over() => return Login::Gone,
            Ok(pod) => pod,
            Err(error) if error.is_not_found() => return Login::Gone,
            Err(_) => return Login::NotYet,
        };
        let Some(endpoint) = pod.ssh.and_then(|ssh| ssh.direct) else {
            return Login::NotYet;
        };
        // Reading the host key over Runpod's authenticated API is what lets
        // the first login verify the pod instead of trusting the network.
        let host_key = match self
            .api
            .exec(id, &["cat", "/etc/ssh/ssh_host_ed25519_key.pub"])
        {
            Ok(result) if result.exit_code == Some(0) => parse_host_key(&result.stdout),
            Ok(_) => None,
            Err(_) => return Login::NotYet,
        };
        let logged_in = host_key.is_some_and(|host_key| {
            let written = {
                // The name may belong to a newer pod by now.
                let state = self.state();
                state.pods.get(name).is_some_and(|record| record.is(id))
                    && self.write_ssh_files(name, &endpoint, &host_key).is_ok()
            };
            written && self.login_works(name, &endpoint)
        });
        if logged_in {
            Login::Ready
        } else {
            Login::ContainerUp
        }
    }

    fn start_lease(&self, name: &str, id: &str) -> bool {
        let Some((renewing, ends)) = self
            .state()
            .pods
            .get(name)
            .filter(|record| record.is(id))
            .map(|record| (Arc::clone(&record.renewing), record.ends))
        else {
            return true;
        };
        let _order = renewing.lock().expect("lease lock poisoned");
        let expires = (unix_now() + LEASE).min(ends);
        if self.api.set_stop_at(id, expires).is_err() {
            return false;
        }
        if let Some(record) = self.state().pods.get_mut(name)
            && record.is(id)
            && record.phase == Phase::Starting
        {
            record.expires = expires;
            record.phase = Phase::Ready;
        }
        true
    }

    /// Answers within a slice of time, so that a client that went away does
    /// not hold its request slot for the whole boot.
    fn wait(&self, name: &str) -> Response {
        let deadline = Instant::now() + WAIT_SLICE;
        loop {
            {
                let state = self.state();
                match state.pods.get(name) {
                    Some(record) if record.phase == Phase::Ready => {
                        return ready(&state, name)
                            .map(|record| {
                                format!(
                                    "{name} is ready. Lease: {} left. Log in with `pod ssh {name}`.\n",
                                    span(record.expires.saturating_sub(unix_now()))
                                )
                            })
                            .into();
                    }
                    Some(Record {
                        phase: Phase::Ending(reason),
                        ..
                    }) => return Response::error(format!("{name} is being deleted: {reason}")),
                    None => return Response::error(missing(&state, name)),
                    Some(record) if Instant::now() >= deadline => {
                        return Response {
                            retry: true,
                            stderr: format!(
                                "{name} is still starting ({})\n",
                                span(unix_now().saturating_sub(record.created))
                            ),
                            ..Response::ok("")
                        };
                    }
                    Some(_) => {}
                }
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Resets the lease for a login the sandbox is about to make. The login
    /// itself runs in the sandbox with the files in the runtime directory.
    fn connect(&self, name: &str) -> Response {
        match self.extend(name, LEASE) {
            Ok(_) => Response::ok(""),
            Err(Extend::Refused(error)) => Response::error(error),
            // The pod is still there; losing one extension is no reason to
            // keep the agent out of it.
            Err(Extend::Failed(error)) => Response {
                stderr: format!("pod: warning: could not reset the lease: {error}\n"),
                ..Response::ok("")
            },
        }
    }

    fn renew(&self, name: &str, seconds: u64) -> Result<String, String> {
        let (expires, ends) = self
            .extend(name, seconds)
            .map_err(|(Extend::Refused(error) | Extend::Failed(error))| error)?;
        let capped = if expires == ends {
            " This is the pod's maximum lifetime; it cannot be renewed further."
        } else {
            ""
        };
        Ok(format!(
            "{name}: lease has {} left, until {}.{capped}\n",
            span(expires.saturating_sub(unix_now())),
            clock(expires)
        ))
    }

    /// Moves the lease to `seconds` from now, never earlier than it already
    /// is and never past the pod's lifetime. Returns the lease and lifetime.
    fn extend(&self, name: &str, seconds: u64) -> Result<(u64, u64), Extend> {
        let renewing = {
            let state = self.state();
            Arc::clone(&ready(&state, name).map_err(Extend::Refused)?.renewing)
        };
        let _order = renewing.lock().expect("lease lock poisoned");
        let (id, expires, ends) = {
            let state = self.state();
            let record = ready(&state, name).map_err(Extend::Refused)?;
            let id = record.id.clone().expect("a ready pod has an id");
            (id, record.expires, record.ends)
        };
        let target = (unix_now() + seconds).min(ends);
        if target <= expires + LEASE_SLACK {
            return Ok((expires, ends));
        }
        if let Err(error) = self.api.set_stop_at(&id, target) {
            self.sync_now.store(true, Ordering::Release);
            return Err(if error.is_not_found() {
                Extend::Refused(format!(
                    "{name} no longer exists on Runpod; its container probably exited"
                ))
            } else {
                Extend::Failed(error.to_string())
            });
        }
        let mut state = self.state();
        // The old lease may have run out during the request. The reaper leaves
        // a pod alone while its lease is being changed, so the new one counts.
        match state.pods.get_mut(name).filter(|record| record.is(&id)) {
            Some(record) if record.phase == Phase::Ready => {
                record.expires = target;
                Ok((target, ends))
            }
            _ => Err(Extend::Refused(format!(
                "{name} was deleted in the meantime"
            ))),
        }
    }

    fn delete(&self, name: &str) -> Result<String, String> {
        let (id, created, rate) = {
            let state = self.state();
            let record = state.pods.get(name).ok_or_else(|| missing(&state, name))?;
            let id = record
                .id
                .clone()
                .ok_or_else(|| format!("{name} is still being created; try again in a moment"))?;
            (id, record.created, record.rate)
        };
        self.end(name, &id, "it was deleted with `pod delete`")
            .map_err(|error| {
                format!(
                    "could not delete {name} yet: {error}; the bridge keeps trying, and Runpod stops the pod when its lease ends"
                )
            })?;
        let lived = unix_now().saturating_sub(created);
        Ok(format!(
            "Deleted {name} after {}, about {}.\n",
            span(lived),
            dollars(rate * lived as f64 / 3600.0)
        ))
    }

    /// Deletes a pod. The record stays until Runpod confirms, and the reaper
    /// retries until it does. The id matters: a name can be taken over by a
    /// newer pod at any moment.
    fn end(&self, name: &str, id: &str, reason: &str) -> Result<(), String> {
        match self.state().pods.get_mut(name) {
            Some(record) if record.is(id) => {
                if !matches!(record.phase, Phase::Ending(_)) {
                    record.phase = Phase::Ending(reason.to_string());
                }
            }
            _ => return Ok(()),
        }
        self.api.delete_pod(id).map_err(|error| error.to_string())?;
        let mut state = self.state();
        if state.pods.get(name).is_some_and(|record| record.is(id)) {
            let record = state.pods.remove(name).expect("record was just found");
            let reason = match record.phase {
                Phase::Ending(reason) => reason,
                _ => reason.to_string(),
            };
            let at = unix_now();
            state.ended.insert(name.to_string(), Ended { at, reason });
            while state.ended.len() > ENDED_LIMIT {
                let oldest = state
                    .ended
                    .iter()
                    .min_by_key(|(_, ended)| ended.at)
                    .map(|(name, _)| name.clone());
                oldest.and_then(|name| state.ended.remove(&name));
            }
            self.remove_files(name);
        }
        Ok(())
    }

    /// Ends pods whose lease is over and retries unfinished deletions.
    fn reap(&self, now: u64) -> Vec<String> {
        let due = self
            .state()
            .pods
            .iter_mut()
            .filter_map(|(name, record)| {
                let id = record.id.clone()?;
                // While the lease is being changed, the outcome decides.
                let Ok(_order) = record.renewing.try_lock() else {
                    return None;
                };
                let reason = match &record.phase {
                    Phase::Ending(reason) => reason.clone(),
                    _ if now < record.expires => return None,
                    Phase::Starting => {
                        format!("it did not accept logins within {}", span(BOOT_LIMIT))
                    }
                    Phase::Ready if now >= record.ends => format!(
                        "it reached the maximum lifetime of {}",
                        span(self.limits.max_lifetime)
                    ),
                    Phase::Ready => {
                        "its lease ran out; renew a pod you still need with `pod renew`".to_string()
                    }
                };
                record.phase = Phase::Ending(reason.clone());
                Some((name.clone(), id, reason))
            })
            .collect::<Vec<_>>();
        due.into_iter()
            .map(|(name, id, reason)| match self.end(&name, &id, &reason) {
                Ok(()) => format!("ended {name}: {reason}"),
                Err(error) => format!("could not delete {name}, will retry: {error}"),
            })
            .collect()
    }

    /// Compares the account with what the bridge knows: drops pods that are
    /// gone, and deletes finished ones and ones nobody is responsible for.
    fn sync(&self) -> Result<Vec<String>, String> {
        let known = self
            .state()
            .pods
            .iter()
            .filter(|(_, record)| !matches!(record.phase, Phase::Ending(_)))
            .filter_map(|(name, record)| Some((name.clone(), record.id.clone()?)))
            .collect::<Vec<_>>();
        // Taken before listing, so a session found dead has made all the pods
        // it ever will.
        let dead = dead_sessions(&self.private_dir.join("sessions"), &self.session.id);
        let pods = self.api.pods().map_err(|error| error.to_string())?;
        let mut events = Vec::new();

        for (name, id) in known {
            let over = match pods.iter().find(|pod| pod.id == id) {
                Some(pod) => pod.is_over(),
                // A listing can lag behind; only a direct answer counts.
                None => match self.api.pod(&id) {
                    Ok(pod) => pod.is_over(),
                    Err(error) => error.is_not_found(),
                },
            };
            if over {
                let reason = "its container exited, or it was removed outside the sandbox";
                let _ = self.end(&name, &id, reason);
                events.push(format!("ended {name}: {reason}"));
            }
        }

        let own_prefix = self.own_prefix();
        let mut unfinished = BTreeSet::new();
        for pod in pods.iter().filter(|pod| pod.name.starts_with(POD_PREFIX)) {
            let abandoned = match pod.name.strip_prefix(&own_prefix) {
                Some(name) => match self.state().pods.get(name) {
                    // A create in flight: this may be its pod.
                    Some(Record { id: None, .. }) => false,
                    Some(record) => !record.is(&pod.id),
                    None => true,
                },
                None => pod.is_over() || dead.iter().any(|session| session.owns(&pod.name)),
            };
            if !abandoned {
                continue;
            }
            match self.api.delete_pod(&pod.id) {
                Ok(()) => events.push(format!("deleted leftover pod {}", pod.name)),
                Err(error) => {
                    unfinished.insert(pod.name.clone());
                    events.push(format!("could not delete leftover {}: {error}", pod.name));
                }
            }
        }
        for session in dead {
            if !unfinished.iter().any(|name| session.owns(name)) {
                let _ = fs::remove_file(&session.file);
            }
        }
        Ok(events)
    }

    /// Deletes everything this bridge started. Returns whether nothing is
    /// left; if something is, the session file stays for another bridge to
    /// find, and the lease stops the pod meanwhile.
    fn clean_up(&self, log: &dyn Fn(&str)) -> bool {
        for attempt in 0..10 {
            if attempt > 0 {
                thread::sleep(Duration::from_secs(2));
            }
            let known = self
                .state()
                .pods
                .iter()
                .filter_map(|(name, record)| Some((name.clone(), record.id.clone()?)))
                .collect::<Vec<_>>();
            for (name, id) in known {
                if let Err(error) = self.end(&name, &id, "the sandbox exited") {
                    log(&format!("could not delete {name}: {error}"));
                }
            }
            if !self.state().pods.is_empty() {
                continue;
            }
            match self.api.pods() {
                Ok(pods) => {
                    let prefix = self.own_prefix();
                    let left = pods
                        .iter()
                        .filter(|pod| pod.name.starts_with(&prefix))
                        .filter(|pod| self.api.delete_pod(&pod.id).is_err())
                        .count();
                    if left == 0 {
                        return !self.unsettled.load(Ordering::Acquire);
                    }
                }
                // Without a key nothing was ever created.
                Err(Error::Key(_)) => return true,
                Err(error) => log(&format!("could not list pods: {error}")),
            }
        }
        false
    }

    fn pods_dir(&self) -> PathBuf {
        self.runtime_dir.join("pods")
    }

    fn pod_dir(&self, name: &str) -> PathBuf {
        self.pods_dir().join(name)
    }

    fn remove_files(&self, name: &str) {
        let _ = fs::remove_dir_all(self.pod_dir(name));
    }

    /// Makes the pod's own key pair and returns the public half. The private
    /// half opens this one pod, so the sandbox may hold it.
    fn generate_key(&self, name: &str) -> Result<String, String> {
        self.remove_files(name);
        let directory = self.pod_dir(name);
        make_private_dir(&directory)?;
        let keygen = host_tool("ssh-keygen", &self.workspace_root)
            .ok_or("ssh-keygen was not found in PATH")?;
        let key = directory.join("id");
        let output = Command::new(keygen)
            .args(["-q", "-t", "ed25519", "-N", "", "-C"])
            .arg(format!("{POD_PREFIX}{name}"))
            .arg("-f")
            .arg(&key)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("could not run ssh-keygen: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "ssh-keygen failed: {}",
                one_line(&String::from_utf8_lossy(&output.stderr))
            ));
        }
        fs::read_to_string(directory.join("id.pub"))
            .map(|key| key.trim().to_string())
            .map_err(|error| format!("could not read the pod's public key: {error}"))
    }

    fn write_ssh_files(
        &self,
        name: &str,
        endpoint: &SshEndpoint,
        host_key: &str,
    ) -> Result<(), String> {
        let directory = self.pod_dir(name);
        write_private(
            &directory.join("known_hosts"),
            &format!("{} {host_key}\n", host_alias(name)),
        )?;
        let inside = Path::new(CONTAINER_RUNTIME_DIR).join("pods").join(name);
        let mut config = format!("Host {name}\n");
        for (option, value) in ssh_options(name, &inside, endpoint)? {
            config += &format!("  {option} {value}\n");
        }
        write_private(&directory.join("ssh_config"), &config)
    }

    fn login_works(&self, name: &str, endpoint: &SshEndpoint) -> bool {
        let (Some(ssh), Ok(options)) = (
            host_tool("ssh", &self.workspace_root),
            ssh_options(name, &self.pod_dir(name), endpoint),
        ) else {
            return false;
        };
        let mut command = Command::new(ssh);
        command.args(["-F", "/dev/null", "-T", "-o", "BatchMode=yes"]);
        for (option, value) in options {
            command.arg("-o").arg(format!("{option}={value}"));
        }
        command
            .arg(name)
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let Ok(mut child) = command.spawn() else {
            return false;
        };
        let deadline = Instant::now() + SSH_CHECK_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
}

enum Login {
    Ready,
    /// The container runs, but nobody can log in (yet).
    ContainerUp,
    NotYet,
    Gone,
}

#[derive(Debug)]
enum Extend {
    /// The pod cannot be used.
    Refused(String),
    /// The pod is fine, but Runpod did not take the new lease.
    Failed(String),
}

struct DeadSession {
    id: String,
    file: PathBuf,
    _lock: File,
}

impl DeadSession {
    fn owns(&self, pod: &str) -> bool {
        pod.strip_prefix(POD_PREFIX)
            .and_then(|rest| rest.strip_prefix(&self.id))
            .is_some_and(|rest| rest.starts_with('-'))
    }
}

fn private_dir(home: &Path) -> PathBuf {
    home.join(".claude-sandbox/runpod")
}

fn key_file(home: &Path) -> PathBuf {
    private_dir(home).join("api-key")
}

/// A program from PATH that the sandbox cannot have put there: one in the
/// workspace would run on the host with the user's rights.
fn host_tool(name: &str, workspace: &Path) -> Option<PathBuf> {
    tool_outside(&env::var_os("PATH")?, name, workspace)
}

fn tool_outside(path: &OsStr, name: &str, workspace: &Path) -> Option<PathBuf> {
    let workspace = canonicalize_for_comparison(workspace);
    env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .filter(|directory| !canonicalize_for_comparison(directory).starts_with(&workspace))
        .filter_map(|directory| executable_in(&directory, name))
        .find(|program| !program.starts_with(&workspace))
}

/// The first of the host directories that would show the Runpod key to a
/// sandbox they are mounted in.
pub(crate) fn key_exposed_by<'a>(
    home: &Path,
    mut mounts: impl Iterator<Item = &'a Path>,
) -> Option<&'a Path> {
    let key = canonicalize_for_comparison(&key_file(home));
    let private = canonicalize_for_comparison(&private_dir(home));
    mounts.find(|mount| {
        let mount = canonicalize_for_comparison(mount);
        paths_overlap(&mount, &private) || paths_overlap(&mount, &key)
    })
}

fn make_private_dir(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))
}

fn private_file(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))
}

fn write_private(path: &Path, content: &str) -> Result<(), String> {
    let _ = fs::remove_file(path);
    private_file(path)?
        .write_all(content.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

fn open_session(directory: &Path) -> Result<Session, String> {
    make_private_dir(directory)?;
    let id = random_hex_bytes(4)?;
    // Locked before it gets its name: another bridge must never see the file
    // unlocked and take this session for a dead one.
    let staged = directory.join(format!(".{id}"));
    let lock = private_file(&staged)?;
    lock.lock()
        .map_err(|error| format!("could not lock the pod session: {error}"))?;
    let file = directory.join(&id);
    // Unlike a rename, a link never replaces a session with the same id.
    let linked = fs::hard_link(&staged, &file);
    let _ = fs::remove_file(&staged);
    linked.map_err(|error| format!("could not record the pod session: {error}"))?;
    Ok(Session {
        id,
        file,
        _lock: lock,
    })
}

/// Sessions on this host whose bridge is gone, with their locks held so that
/// only one bridge cleans up after each.
fn dead_sessions(directory: &Path, own: &str) -> Vec<DeadSession> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let id = entry.file_name().into_string().ok()?;
            if id == own || id.len() != 8 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let lock = File::open(entry.path()).ok()?;
            match lock.try_lock() {
                Ok(()) => Some(DeadSession {
                    id,
                    file: entry.path(),
                    _lock: lock,
                }),
                Err(TryLockError::WouldBlock | TryLockError::Error(_)) => None,
            }
        })
        .collect()
}

/// Checks that need no request, one `OK` or `FAIL` line each.
fn local_checks(
    private_dir: &Path,
    workspace_root: &Path,
    key: Result<String, String>,
) -> Vec<String> {
    let private = canonicalize_for_comparison(private_dir);
    let workspace = canonicalize_for_comparison(workspace_root);
    let mut lines = vec![if paths_overlap(&private, &workspace) {
        "FAIL the workspace overlaps ~/.claude-sandbox, which would show the Runpod key to the agent; launch claude-sandbox from a project directory instead of your home directory".to_string()
    } else {
        "OK   Workspace does not overlap the Runpod key".to_string()
    }];
    for tool in ["ssh", "ssh-keygen"] {
        if host_tool(tool, &workspace).is_none() {
            lines.push(format!(
                "FAIL {tool} was not found in PATH; install the OpenSSH client"
            ));
        }
    }
    lines.push(match key {
        Ok(_) => "OK   Runpod API key found".to_string(),
        Err(error) => format!("FAIL {error} (see {DOCS})"),
    });
    lines
}

fn ready<'a>(state: &'a State, name: &str) -> Result<&'a Record, String> {
    let record = state.pods.get(name).ok_or_else(|| missing(state, name))?;
    match &record.phase {
        Phase::Ready if unix_now() < record.expires => Ok(record),
        Phase::Ready => Err(format!("the lease of {name} ran out; it is being deleted")),
        Phase::Starting => Err(format!(
            "{name} is still starting; wait for it with `pod wait {name}`"
        )),
        Phase::Ending(reason) => Err(format!("{name} is being deleted: {reason}")),
    }
}

fn missing(state: &State, name: &str) -> String {
    match state.ended.get(name) {
        Some(Ended { at, reason }) => {
            format!("{name} was deleted at {}: {reason}", clock(*at))
        }
        None => format!("no pod named '{name}'"),
    }
}

/// The sandbox pods on the account that still run. Stopped ones are not billed
/// and wait for a sync to delete them.
fn running(pods: &[Pod]) -> impl Iterator<Item = &Pod> {
    pods.iter()
        .filter(|pod| pod.name.starts_with(POD_PREFIX) && !pod.is_over())
}

/// Number and hourly cost of the running sandbox pods.
fn in_use(pods: &[Pod]) -> (usize, f64) {
    running(pods).fold((0, 0.0), |(count, hourly), pod| {
        (count + 1, hourly + pod.cost.unwrap_or(0.0))
    })
}

fn check_limits(limits: &Limits, pods: &[Pod], price: f64) -> Result<(), String> {
    let (count, hourly) = in_use(pods);
    if let Some(pod) = running(pods).find(|pod| pod.cost.is_none()) {
        return Err(format!(
            "Runpod does not say what {} costs, so the cost limit cannot be checked; try again shortly",
            pod.name
        ));
    }
    if count >= limits.max_count {
        return Err(format!(
            "{count} pods are running, counting every sandbox of the user, and the limit is {}; delete one of yours, or ask the user to raise --pod-max-count",
            limits.max_count
        ));
    }
    // A type without a price would slip past the cost limit.
    if !price.is_finite() || price <= 0.0 {
        return Err("Runpod lists no price for this hardware".to_string());
    }
    if hourly + price > limits.max_hourly + RATE_EPSILON {
        return Err(format!(
            "this pod costs {}/hour and {}/hour is already in use, counting every sandbox of the user, over the limit of {}/hour; pick cheaper hardware, delete one of your pods, or ask the user to raise --pod-max-hourly",
            dollars(price),
            dollars(hourly),
            dollars(limits.max_hourly)
        ));
    }
    Ok(())
}

fn launch_error(error: &Error, hardware: &Hardware) -> String {
    let hint = match (error, hardware) {
        (Error::Api { .. }, Hardware::Gpu { .. }) => {
            "; if it is out of stock, try again shortly or pick another type from `pod gpus`"
        }
        (Error::Api { .. }, Hardware::Cpu { .. }) => {
            "; if it is out of stock, try again shortly or pick another type from `pod cpus`"
        }
        _ => "",
    };
    format!("{error}{hint}")
}

fn find_gpu<'a>(gpus: &'a [Gpu], wanted: &str) -> Result<&'a Gpu, String> {
    gpus.iter()
        .find(|gpu| gpu.name.eq_ignore_ascii_case(wanted) || gpu.id.eq_ignore_ascii_case(wanted))
        .filter(|gpu| gpu.secure)
        .ok_or_else(|| format!("unknown GPU type '{wanted}'; `pod gpus --all` lists them"))
}

fn find_cpu<'a>(cpus: &'a [Cpu], wanted: &str) -> Result<&'a Cpu, String> {
    cpus.iter()
        .find(|cpu| cpu.id.eq_ignore_ascii_case(wanted))
        .ok_or_else(|| format!("unknown CPU type '{wanted}'; `pod cpus` lists them"))
}

fn host_alias(name: &str) -> String {
    format!("{POD_PREFIX}pod-{name}")
}

/// Everything the SSH client needs to reach this pod and nothing else.
fn ssh_options(
    name: &str,
    directory: &Path,
    endpoint: &SshEndpoint,
) -> Result<Vec<(&'static str, String)>, String> {
    let valid_host = endpoint.host.parse::<IpAddr>().is_ok()
        || (endpoint
            .host
            .starts_with(|first: char| first.is_ascii_alphanumeric())
            && endpoint
                .host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-')));
    let valid_user = endpoint
        .username
        .starts_with(|first: char| first.is_ascii_lowercase())
        && endpoint.username.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        });
    if !valid_host || !valid_user {
        return Err("Runpod returned an unusable SSH address".to_string());
    }
    let file = |file: &str| format!("\"{}\"", directory.join(file).display());
    Ok(vec![
        ("HostName", endpoint.host.clone()),
        ("Port", endpoint.port.to_string()),
        ("User", endpoint.username.clone()),
        ("IdentityFile", file("id")),
        ("IdentitiesOnly", "yes".to_string()),
        ("IdentityAgent", "none".to_string()),
        ("HostKeyAlias", host_alias(name)),
        ("HostKeyAlgorithms", "ssh-ed25519".to_string()),
        ("UserKnownHostsFile", file("known_hosts")),
        ("GlobalKnownHostsFile", "/dev/null".to_string()),
        ("StrictHostKeyChecking", "yes".to_string()),
        ("UpdateHostKeys", "no".to_string()),
        ("PreferredAuthentications", "publickey".to_string()),
        ("ConnectTimeout", "10".to_string()),
        ("ServerAliveInterval", "15".to_string()),
        ("ServerAliveCountMax", "3".to_string()),
    ])
}

fn parse_host_key(output: &str) -> Option<String> {
    let mut words = output.split_whitespace();
    let (kind, key) = (words.next()?, words.next()?);
    let valid = kind == "ssh-ed25519"
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='));
    valid.then(|| format!("{kind} {key}"))
}

fn summary(name: &str, record: &Record, now: u64) -> Value {
    json!({
        "name": name,
        "status": record.status(),
        "hardware": record.hardware,
        "image": record.image,
        "cost_per_hour": record.rate,
        "cost_so_far": (record.cost_so_far(now) * 10_000.0).round() / 10_000.0,
        "created_at": format_timestamp(record.created),
        "lease_ends_at": (record.phase == Phase::Ready).then(|| format_timestamp(record.expires)),
        "lease_seconds_left":
            (record.phase == Phase::Ready).then(|| record.expires.saturating_sub(now)),
        "lifetime_ends_at": format_timestamp(record.ends),
    })
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("JSON values serialize") + "\n"
}

fn dollars(amount: f64) -> String {
    format!("${amount:.2}")
}

/// `1h 5m`, `9m 40s` or `12s`.
fn span(seconds: u64) -> String {
    match (seconds / 3600, seconds % 3600 / 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, 0) => format!("{minutes}m"),
        (0, minutes, seconds) => format!("{minutes}m {seconds}s"),
        (hours, 0, _) => format!("{hours}h"),
        (hours, minutes, _) => format!("{hours}h {minutes}m"),
    }
}

/// Time of day in UTC: no pod lives long enough to need the date.
fn clock(at: u64) -> String {
    format!("{} UTC", &format_timestamp(at)[11..16])
}

fn in_stock(availability: &Option<String>) -> bool {
    availability.as_deref() != Some("NONE")
}

fn stock(availability: &Option<String>) -> String {
    availability
        .as_deref()
        .unwrap_or("unknown")
        .to_ascii_lowercase()
}

fn row<const N: usize>(cells: [&str; N]) -> Vec<String> {
    cells.map(str::to_string).to_vec()
}

fn table(rows: &[Vec<String>]) -> String {
    let mut widths = vec![0; rows.first().map_or(0, Vec::len)];
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    for row in rows {
        let line = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ");
        text += line.trim_end();
        text.push('\n');
    }
    text
}

fn parse_args(args: &[String]) -> Result<PodCommand, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Ok(PodCommand::Help);
    };
    let flag = |name: &str| match rest {
        [] => Ok(false),
        [only] if only == name => Ok(true),
        _ => Err(format!("usage: pod {verb} [{name}]")),
    };
    let name = || match rest {
        [name] => validate_name(name).map(|()| name.clone()),
        _ => Err(format!("usage: pod {verb} NAME")),
    };
    match verb.as_str() {
        "help" | "--help" | "-h" => Ok(PodCommand::Help),
        "status" if rest.is_empty() => Ok(PodCommand::Status),
        "cpus" if rest.is_empty() => Ok(PodCommand::Cpus),
        "status" | "cpus" => Err(format!("pod {verb} takes no arguments")),
        "gpus" => flag("--all").map(|all| PodCommand::Gpus { all }),
        "list" => flag("--json").map(|json| PodCommand::List { json }),
        "info" => {
            let (name, json) = match rest {
                [name] => (name, false),
                [name, flag] if flag == "--json" => (name, true),
                _ => return Err("usage: pod info NAME [--json]".to_string()),
            };
            validate_name(name)?;
            Ok(PodCommand::Info {
                name: name.clone(),
                json,
            })
        }
        "launch" => parse_launch(rest).map(PodCommand::Launch),
        "wait" => name().map(|name| PodCommand::Wait { name }),
        "connect" => name().map(|name| PodCommand::Connect { name }),
        "renew" => parse_renew(rest),
        "delete" => name().map(|name| PodCommand::Delete { name }),
        _ => Err(format!("unknown command '{verb}'; see `pod help`")),
    }
}

fn parse_renew(args: &[String]) -> Result<PodCommand, String> {
    let (name, seconds) = match args {
        [name] => (name, LEASE),
        [name, flag, value] if flag == "--for" => {
            let seconds = parse_duration(value)
                .filter(|seconds| *seconds <= MAX_RENEWAL)
                .ok_or_else(|| {
                    format!(
                        "--for must be a duration such as 45m, at most {}; renew again later if you need longer",
                        span(MAX_RENEWAL)
                    )
                })?;
            (name, seconds)
        }
        _ => return Err("usage: pod renew NAME [--for DURATION]".to_string()),
    };
    validate_name(name)?;
    Ok(PodCommand::Renew {
        name: name.clone(),
        seconds,
    })
}

fn parse_launch(args: &[String]) -> Result<LaunchOptions, String> {
    let name = args
        .first()
        .filter(|name| !name.starts_with('-'))
        .ok_or("usage: pod launch NAME (--gpu TYPE | --cpu TYPE) [OPTION...]")?;
    validate_name(name)?;
    let (mut gpu, mut cpu) = (None, None);
    let (mut gpu_count, mut vcpus) = (None, None);
    let (mut image, mut disk, mut min_cuda) = (None, None, None);
    let mut index = 1;
    while index < args.len() {
        let flag = args[index].as_str();
        let target = match flag {
            "--gpu" => &mut gpu,
            "--cpu" => &mut cpu,
            "--gpu-count" => &mut gpu_count,
            "--vcpus" => &mut vcpus,
            "--image" => &mut image,
            "--disk" => &mut disk,
            "--min-cuda" => &mut min_cuda,
            _ => return Err(format!("unknown launch option '{flag}'; see `pod help`")),
        };
        if target.is_some() {
            return Err(format!("{flag} was given twice"));
        }
        *target = Some(required_value(args, &mut index, flag)?.to_string());
        index += 1;
    }
    let number = |value: Option<String>, flag: &str, default: u32| match value {
        None => Ok(default),
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|number| (1..=1000).contains(number))
            .ok_or_else(|| format!("{flag} must be a whole number")),
    };
    let hardware = match (gpu, cpu) {
        (Some(kind), None) if vcpus.is_none() => Hardware::Gpu {
            kind,
            count: number(gpu_count, "--gpu-count", 1)?,
        },
        (None, Some(kind)) if gpu_count.is_none() && min_cuda.is_none() => Hardware::Cpu {
            kind,
            vcpus: number(vcpus, "--vcpus", DEFAULT_VCPUS)?,
        },
        (Some(_), None) => return Err("--vcpus applies to --cpu pods only".to_string()),
        (None, Some(_)) => {
            return Err("--gpu-count and --min-cuda apply to --gpu pods only".to_string());
        }
        _ => {
            return Err(
                "choose the hardware with either --gpu TYPE (see `pod gpus`) or --cpu TYPE (see `pod cpus`)"
                    .to_string(),
            );
        }
    };
    let disk = number(disk, "--disk", DEFAULT_DISK)?;
    if !DISK_RANGE.contains(&disk) {
        return Err(format!(
            "--disk must be from {} through {} GB",
            DISK_RANGE.start(),
            DISK_RANGE.end()
        ));
    }
    let image = image.unwrap_or_else(|| DEFAULT_IMAGE.to_string());
    if image.len() > 255
        || !image.starts_with(|first: char| first.is_ascii_alphanumeric())
        || !image.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b':' | b'@' | b'-')
        })
    {
        return Err(format!("invalid image reference '{image}'"));
    }
    if let Some(version) = &min_cuda
        && !version.split_once('.').is_some_and(|(major, minor)| {
            [major, minor].iter().all(|part| {
                !part.is_empty()
                    && part.len() <= 3
                    && part.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
    {
        return Err("--min-cuda must be a version such as 13.0".to_string());
    }
    Ok(LaunchOptions {
        name: name.clone(),
        hardware,
        image,
        disk,
        min_cuda,
    })
}

/// The sandbox pods on the account, for the admin portal. Answers are reused
/// for a few seconds, as open pages share Runpod's request quota with the
/// bridges.
pub(crate) fn portal_pods() -> Result<Value, String> {
    static CACHE: Mutex<Option<(Instant, Result<Value, String>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, answer)) = cache.as_ref()
        && at.elapsed() < PORTAL_CACHE
    {
        return answer.clone();
    }
    let home = env::var_os("HOME").map_or_else(|| PathBuf::from("/root"), PathBuf::from);
    let answer = Client::new(runpod::API_URL, &key_file(&home))
        .and_then(|client| client.raw_pods().map_err(|error| error.to_string()))
        .map(|pods| pods.iter().filter_map(portal_pod).collect());
    *cache = Some((Instant::now(), answer.clone()));
    answer
}

fn portal_pod(pod: &Value) -> Option<Value> {
    let name = pod["name"].as_str()?;
    name.starts_with(POD_PREFIX).then(|| {
        let hardware = match (pod["gpu"]["id"].as_str(), pod["cpu"]["id"].as_str()) {
            (Some(gpu), _) => match pod["gpu"]["count"].as_u64() {
                Some(count) if count > 1 => format!("{count} x {gpu}"),
                _ => gpu.to_string(),
            },
            (None, Some(cpu)) => match pod["cpu"]["vcpuCount"].as_u64() {
                Some(count) => format!("{cpu} {count} vCPU"),
                None => cpu.to_string(),
            },
            (None, None) => String::new(),
        };
        json!({
            "name": name,
            "status": pod["status"],
            "hardware": hardware,
            "image": pod["image"],
            "cost": pod["cost"],
            "created_at": pod["createdAt"],
            "stop_at": pod["stopAt"],
        })
    })
}

/// Setup problems that can be found without contacting Runpod.
pub(crate) fn preflight(home: &Path, workspace_root: &Path) -> Vec<String> {
    let key = Client::new(runpod::API_URL, &key_file(home)).and_then(|client| client.key());
    local_checks(&private_dir(home), workspace_root, key)
        .into_iter()
        .filter(|line| line.starts_with("FAIL "))
        .collect()
}

pub fn run(
    socket_path: &str,
    log_path: &Path,
    workspace_root: &Path,
    runtime_dir: &Path,
    parent_pid: u32,
    limits: Limits,
) {
    let fail = |message: String| -> ! {
        eprintln!("pod-proxy: {message}");
        process::exit(1);
    };
    let log = proxy_log::open(log_path)
        .map(|file| Arc::new(Mutex::new(file)))
        .unwrap_or_else(|error| fail(format!("failed to open {}: {error}", log_path.display())));
    let home = env::var_os("HOME").map_or_else(|| PathBuf::from("/root"), PathBuf::from);
    let bridge = PodBridge::new(runpod::API_URL, &home, workspace_root, runtime_dir, limits)
        .map(Arc::new)
        .unwrap_or_else(|error| fail(error));
    let bound = proxy_socket::bind(Path::new(socket_path))
        .unwrap_or_else(|error| fail(format!("failed to bind {socket_path}: {error}")));
    let listener = bound.listener;
    log_line(
        &log,
        &format!("listening on {socket_path}, session {}", bridge.session.id),
    );

    let (watched, watch_log, identity) = (Arc::clone(&bridge), Arc::clone(&log), bound.identity);
    thread::spawn(move || {
        while std::os::unix::process::parent_id() == parent_pid {
            thread::sleep(Duration::from_secs(1));
        }
        log_line(&watch_log, "launcher exited, deleting its pods");
        {
            let _state = watched.state();
            watched.shutting_down.store(true, Ordering::Release);
        }
        if watched.clean_up(&|message| log_line(&watch_log, &format!("ERROR   {message}"))) {
            let _ = fs::remove_file(&watched.session.file);
        }
        let _ = fs::remove_dir_all(watched.pods_dir());
        let _ = identity.remove_if_owned();
        process::exit(0);
    });

    let (reaper, reaper_log) = (Arc::clone(&bridge), Arc::clone(&log));
    thread::spawn(move || {
        let mut last_sync: Option<Instant> = None;
        while !reaper.shutting_down.load(Ordering::Acquire) {
            for event in reaper.reap(unix_now()) {
                log_line(&reaper_log, &format!("LEASE   {event}"));
            }
            let due = last_sync.is_none_or(|last| last.elapsed() >= SYNC_INTERVAL);
            if reaper.sync_now.swap(false, Ordering::AcqRel) || due {
                last_sync = Some(Instant::now());
                // Without a key there is nothing to compare, and `pod status`
                // reports that.
                if reaper.api.key().is_ok() {
                    match reaper.sync() {
                        Ok(events) => events
                            .iter()
                            .for_each(|event| log_line(&reaper_log, &format!("SYNC    {event}"))),
                        Err(error) => log_line(&reaper_log, &format!("ERROR   sync: {error}")),
                    }
                }
            }
            thread::sleep(REAP_INTERVAL);
        }
    });

    let requests = Arc::new(AtomicUsize::new(0));
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) => {
                log_line(&log, &format!("ERROR   connection: {error}"));
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        if stream.set_read_timeout(Some(REQUEST_TIMEOUT)).is_err()
            || stream.set_write_timeout(Some(REQUEST_TIMEOUT)).is_err()
        {
            continue;
        }
        if !reserve_connection(&requests, MAX_REQUESTS) {
            answer(&stream, &Response::error("bridge is busy; retry shortly"));
            continue;
        }
        let (bridge, log, slot) = (
            Arc::clone(&bridge),
            Arc::clone(&log),
            RequestSlot(Arc::clone(&requests)),
        );
        thread::spawn(move || {
            let _slot = slot;
            let mut line = String::new();
            match BufReader::new((&stream).take(1024 * 1024)).read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let response = match serde_json::from_str::<Request>(&line) {
                Ok(request) => {
                    let response = bridge.handle(&request.args);
                    if !response.retry {
                        log_line(
                            &log,
                            &format!(
                                "{} pod {} -> {}{}",
                                if response.exit_code == 0 {
                                    "ALLOWED"
                                } else {
                                    "ERROR  "
                                },
                                truncate_log(escape_log(&request.args.join(" "))),
                                response.exit_code,
                                if response.exit_code == 0 {
                                    String::new()
                                } else {
                                    format!(": {}", truncate_log(one_line(&response.stderr)))
                                }
                            ),
                        );
                    }
                    response
                }
                Err(error) => Response::error(format!("invalid request: {error}")),
            };
            answer(&stream, &response);
        });
    }
}

fn answer(mut stream: &std::os::unix::net::UnixStream, response: &Response) {
    let mut line = serde_json::to_string(response).expect("responses serialize");
    line.push('\n');
    let _ = stream.write_all(line.as_bytes());
    let _ = stream.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;

    const LIMITS: Limits = Limits {
        max_count: 2,
        max_hourly: 1.0,
        max_lifetime: 8 * 3600,
    };

    #[derive(Default)]
    struct Account {
        pods: Vec<Value>,
        requests: Vec<(String, Value)>,
        refuse_deletes: bool,
        /// Creates pods but answers with a server error.
        lose_creates: bool,
        billed_rate: f64,
    }

    /// A stand-in for the Runpod API that keeps an account in memory.
    struct FakeRunpod {
        url: String,
        account: Arc<Mutex<Account>>,
    }

    impl FakeRunpod {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let account = Arc::new(Mutex::new(Account {
                billed_rate: 0.06,
                ..Account::default()
            }));
            let shared = Arc::clone(&account);
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    serve(stream, &shared);
                }
            });
            Self { url, account }
        }

        fn add_pod(&self, id: &str, name: &str, status: &str, cost: f64) {
            self.account
                .lock()
                .unwrap()
                .pods
                .push(json!({ "id": id, "name": name, "status": status, "cost": cost }));
        }

        fn pod_ids(&self) -> Vec<String> {
            let account = self.account.lock().unwrap();
            let ids = account.pods.iter().map(|pod| pod["id"].as_str().unwrap());
            ids.map(str::to_string).collect()
        }

        fn bodies(&self, method_and_path: &str) -> Vec<Value> {
            let account = self.account.lock().unwrap();
            let matching = account
                .requests
                .iter()
                .filter(|(request, _)| request == method_and_path);
            matching.map(|(_, body)| body.clone()).collect()
        }
    }

    fn serve(mut stream: TcpStream, account: &Mutex<Account>) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim().to_ascii_lowercase();
            if header.is_empty() {
                break;
            }
            if let Some(value) = header.strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        let mut words = first.split_whitespace();
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let path = path.split('?').next().unwrap();

        let mut account = account.lock().unwrap();
        account
            .requests
            .push((format!("{method} {path}"), body.clone()));
        let id = path.strip_prefix("/pods/").unwrap_or_default();
        let found = account.pods.iter().position(|pod| pod["id"] == id);
        let (status, answer) = match (method, path) {
            ("GET", "/pods") => (200, json!({ "pods": account.pods })),
            ("GET", "/catalog/cpus") => (
                200,
                json!({ "cpus": [{
                    "id": "cpu3c", "name": "Compute", "vcpu": { "min": 2, "max": 32 },
                    "ramGbPerVcpu": 2, "maxContainerDiskGbPerVcpu": 10,
                    "price": { "securePerVcpu": 0.03 }
                }] }),
            ),
            ("POST", "/pods") => {
                let pod = json!({
                    "id": "new", "name": body["name"], "status": "RUNNING",
                    "cost": account.billed_rate
                });
                account.pods.push(pod.clone());
                if account.lose_creates {
                    (502, Value::Null)
                } else {
                    (201, pod)
                }
            }
            ("DELETE", _) if account.refuse_deletes => (500, json!({ "detail": "try later" })),
            ("DELETE", _) if found.is_some() => {
                account.pods.remove(found.unwrap());
                (204, Value::Null)
            }
            ("GET" | "PATCH", _) if found.is_some() => (200, account.pods[found.unwrap()].clone()),
            _ => (404, json!({ "detail": "pod not found" })),
        };
        let answer = if status == 204 {
            String::new()
        } else {
            answer.to_string()
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        );
    }

    struct Fixture {
        root: PathBuf,
        runpod: FakeRunpod,
        bridge: PodBridge,
    }

    impl Fixture {
        fn new() -> Self {
            let root = env::temp_dir().join(format!(
                "claude-sandbox-pod-{}",
                random_hex_bytes(8).unwrap()
            ));
            make_private_dir(&private_dir(&root.join("home"))).unwrap();
            write_private(&key_file(&root.join("home")), "test-key\n").unwrap();
            let runpod = FakeRunpod::start();
            let bridge = PodBridge::new(
                &runpod.url,
                &root.join("home"),
                &root.join("workspace"),
                &root.join("runtime"),
                LIMITS,
            )
            .unwrap();
            Self {
                root,
                runpod,
                bridge,
            }
        }

        /// Puts a ready pod on the account and in the bridge's books.
        fn ready_pod(&self, name: &str, expires: u64, ends: u64) {
            self.runpod.add_pod(
                name,
                &format!("{}{name}", self.bridge.own_prefix()),
                "RUNNING",
                0.06,
            );
            self.bridge.state().pods.insert(
                name.to_string(),
                Record {
                    id: Some(name.to_string()),
                    hardware: "cpu".to_string(),
                    image: "image".to_string(),
                    rate: 0.06,
                    created: unix_now(),
                    expires,
                    ends,
                    phase: Phase::Ready,
                    renewing: Arc::default(),
                },
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    fn options(line: &str) -> LaunchOptions {
        parse_launch(&args(line)).unwrap()
    }

    #[test]
    fn launch_needs_exactly_one_kind_of_hardware() {
        assert_eq!(
            options("web --gpu A40 --gpu-count 2").hardware,
            Hardware::Gpu {
                kind: "A40".to_string(),
                count: 2
            }
        );
        for refused in [
            "web",
            "web --gpu A40 --cpu cpu3c",
            "web --gpu A40 --vcpus 2",
            "web --cpu cpu3c --gpu-count 1",
            "web --cpu cpu3c --disk 501",
            "web --cpu cpu3c --image -x",
            "Web --cpu cpu3c",
        ] {
            assert!(parse_launch(&args(refused)).is_err(), "{refused}");
        }
    }

    #[test]
    fn renewal_is_limited_to_an_hour_at_a_time() {
        assert!(parse_args(&args("renew web --for 1h")).is_ok());
        assert!(parse_args(&args("renew web --for 61m")).is_err());
    }

    #[test]
    fn limits_count_running_sandbox_pods_only() {
        let pod = |name: &str, status: &str, cost| Pod {
            id: name.to_string(),
            name: name.to_string(),
            status: status.to_string(),
            cost: Some(cost),
            ssh: None,
        };
        let mut pods = vec![
            pod("my-own-pod", "RUNNING", 50.0),
            pod("claude-sandbox-aa-old", "EXITED", 50.0),
            pod("claude-sandbox-aa-web", "RUNNING", 0.6),
        ];
        assert!(check_limits(&LIMITS, &pods, 0.4).is_ok());
        assert!(check_limits(&LIMITS, &pods, 0.41).is_err());
        assert!(check_limits(&LIMITS, &pods, 0.0).is_err());
        pods[2].cost = None;
        assert!(check_limits(&LIMITS, &pods, 0.4).is_err());
        pods[2].cost = Some(0.6);
        pods.push(pod("claude-sandbox-bb-web", "STARTING", 0.1));
        assert!(check_limits(&LIMITS, &pods, 0.1).is_err());
    }

    #[test]
    fn created_pods_stop_on_their_own_and_keep_nothing() {
        let fixture = Fixture::new();
        fixture.bridge.create(&options("web --cpu cpu3c")).unwrap();

        let body = &fixture.runpod.bodies("POST /pods")[0];
        let expires = fixture.bridge.state().pods["web"].expires;
        assert!(expires <= unix_now() + BOOT_LIMIT);
        assert_eq!(body["stopAt"], json!(format_timestamp(expires)));
        assert_eq!(
            body["restarts"],
            json!({ "policy": "NEVER", "terminateOnExit": true })
        );
        assert_eq!(body["ports"], json!(["22/tcp"]));
        assert!(body.get("mounts").is_none());
    }

    #[test]
    fn launch_over_the_limit_creates_nothing() {
        let fixture = Fixture::new();
        fixture
            .runpod
            .add_pod("other", "claude-sandbox-other-x", "RUNNING", 0.95);
        let error = fixture
            .bridge
            .create(&options("web --cpu cpu3c"))
            .unwrap_err();

        assert!(error.contains("over the limit"), "{error}");
        assert!(fixture.runpod.bodies("POST /pods").is_empty());
        assert!(fixture.bridge.state().pods.is_empty());
    }

    #[test]
    fn pod_of_an_unanswered_create_is_deleted() {
        let fixture = Fixture::new();
        fixture.runpod.account.lock().unwrap().lose_creates = true;

        assert!(fixture.bridge.create(&options("web --cpu cpu3c")).is_err());
        assert_eq!(fixture.runpod.bodies("POST /pods").len(), 1);
        assert!(fixture.runpod.pod_ids().is_empty());
    }

    #[test]
    fn work_on_an_old_pod_spares_a_new_one_of_the_same_name() {
        let fixture = Fixture::new();
        let now = unix_now();
        fixture.ready_pod("web", now + 600, now + 3600);
        fixture.bridge.state().pods.get_mut("web").unwrap().phase = Phase::Starting;

        fixture.bridge.end("web", "old", "it is gone").unwrap();
        assert!(fixture.bridge.start_lease("web", "old"));
        assert_eq!(fixture.runpod.pod_ids(), ["web"]);
        assert_eq!(fixture.bridge.state().pods["web"].phase, Phase::Starting);
    }

    #[test]
    fn expiry_waits_for_a_renewal_under_way() {
        let fixture = Fixture::new();
        let now = unix_now();
        fixture.ready_pod("web", now, now + 3600);
        let renewing = Arc::clone(&fixture.bridge.state().pods["web"].renewing);

        let order = renewing.lock().unwrap();
        assert!(fixture.bridge.reap(now).is_empty());
        drop(order);
        assert_eq!(fixture.bridge.reap(now).len(), 1);
        assert!(fixture.runpod.pod_ids().is_empty());
    }

    #[test]
    fn queries_are_limited_by_the_minute() {
        let fixture = Fixture::new();
        let now = Instant::now();
        assert!((0..MAX_QUERIES).all(|_| fixture.bridge.reserve_query(now)));
        assert!(!fixture.bridge.reserve_query(now + Duration::from_secs(59)));
        assert!(fixture.bridge.reserve_query(now + Duration::from_secs(60)));
    }

    #[test]
    fn host_tools_never_come_from_the_workspace() {
        let fixture = Fixture::new();
        let (bin, outside) = (fixture.root.join("workspace/bin"), fixture.root.join("bin"));
        for directory in [&bin, &outside] {
            make_private_dir(directory).unwrap();
            fs::write(directory.join("ssh"), "").unwrap();
            fs::set_permissions(directory.join("ssh"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let find = |directories: &[&Path]| {
            let path = env::join_paths(directories).unwrap();
            tool_outside(&path, "ssh", &fixture.root.join("workspace"))
        };
        assert_eq!(find(&[&bin, Path::new(".")]), None);
        assert_eq!(
            find(&[&bin, &outside]),
            fs::canonicalize(outside.join("ssh")).ok()
        );
    }

    #[test]
    fn mounts_that_show_the_key_are_found() {
        let fixture = Fixture::new();
        let home = fixture.root.join("home");
        let project = home.join("project");
        make_private_dir(&project).unwrap();
        let link = fixture.root.join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();

        let exposed = |mount: &Path| key_exposed_by(&home, [mount].into_iter()).is_some();
        assert!(!exposed(&project));
        assert!(exposed(&home));
        assert!(exposed(&link));
        assert!(exposed(&key_file(&home)));
        // A key kept elsewhere behind a symlink is protected where it is.
        fs::rename(key_file(&home), project.join("key")).unwrap();
        std::os::unix::fs::symlink(project.join("key"), key_file(&home)).unwrap();
        assert!(exposed(&project));
    }

    #[test]
    fn pod_billed_above_the_limit_is_deleted_again() {
        let fixture = Fixture::new();
        fixture.runpod.account.lock().unwrap().billed_rate = 1.5;

        assert!(fixture.bridge.create(&options("web --cpu cpu3c")).is_err());
        assert!(fixture.runpod.pod_ids().is_empty());
    }

    #[test]
    fn lease_never_shortens_and_stops_at_the_lifetime() {
        let fixture = Fixture::new();
        let now = unix_now();
        fixture.ready_pod("web", now + 1800, now + 3000);

        assert_eq!(
            fixture.bridge.extend("web", LEASE).unwrap(),
            (now + 1800, now + 3000)
        );
        assert!(fixture.runpod.bodies("PATCH /pods/web").is_empty());
        assert_eq!(
            fixture.bridge.extend("web", 3600).unwrap(),
            (now + 3000, now + 3000)
        );
        assert_eq!(
            fixture.runpod.bodies("PATCH /pods/web"),
            [json!({ "stopAt": format_timestamp(now + 3000) })]
        );
    }

    #[test]
    fn expired_pod_is_deleted_once_runpod_lets_it() {
        let fixture = Fixture::new();
        let now = unix_now();
        fixture.ready_pod("over", now - 1, now + 3600);
        fixture.ready_pod("kept", now + 60, now + 3600);
        fixture.runpod.account.lock().unwrap().refuse_deletes = true;

        fixture.bridge.reap(now);
        assert!(fixture.bridge.extend("over", LEASE).is_err());
        assert_eq!(fixture.runpod.pod_ids(), ["over", "kept"]);

        fixture.runpod.account.lock().unwrap().refuse_deletes = false;
        fixture.bridge.reap(now);
        assert_eq!(fixture.runpod.pod_ids(), ["kept"]);
        let error = fixture.bridge.info("over", false, now).unwrap_err();
        assert!(error.contains("lease ran out"), "{error}");
    }

    #[test]
    fn sync_deletes_abandoned_pods_and_nothing_else() {
        let fixture = Fixture::new();
        let sessions = fixture.bridge.private_dir.join("sessions");
        let alive = open_session(&sessions).unwrap();
        let dead = open_session(&sessions).unwrap().id;
        let now = unix_now();
        fixture.ready_pod("mine", now + 600, now + 3600);
        let own = fixture.bridge.own_prefix();
        for (id, name, status) in [
            ("user", "my-own-pod", "EXITED"),
            ("unclaimed", format!("{own}lost").as_str(), "RUNNING"),
            ("dead", &format!("{POD_PREFIX}{dead}-web"), "RUNNING"),
            ("alive", &format!("{POD_PREFIX}{}-web", alive.id), "RUNNING"),
            ("done", &format!("{POD_PREFIX}{}-old", alive.id), "EXITED"),
            ("elsewhere", "claude-sandbox-0000ffff-web", "RUNNING"),
        ] {
            fixture.runpod.add_pod(id, name, status, 0.06);
        }

        fixture.bridge.sync().unwrap();
        assert_eq!(
            fixture.runpod.pod_ids(),
            ["mine", "user", "alive", "elsewhere"]
        );
        assert!(!sessions.join(&dead).exists());
        assert!(sessions.join(&alive.id).exists());
        assert!(fixture.bridge.state().pods.contains_key("mine"));
    }

    #[test]
    fn portal_shows_sandbox_pods_only() {
        assert_eq!(portal_pod(&json!({"name": "my-own-pod"})), None);
        let pod = portal_pod(&json!({
            "name": "claude-sandbox-0000ffff-web",
            "gpu": {"id": "NVIDIA A40", "count": 2},
            "env": {"SECRET": "value"},
        }))
        .unwrap();
        assert_eq!(pod["hardware"], "2 x NVIDIA A40");
        assert!(!pod.to_string().contains("SECRET"));
    }

    #[test]
    fn exposed_key_is_refused() {
        let fixture = Fixture::new();
        let key = fixture.bridge.private_dir.join("api-key");
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(fixture.bridge.require_setup().is_err());

        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(fixture.bridge.require_setup().is_ok());
        let home = fixture.root.join("home");
        let overlapping = local_checks(&private_dir(&home), &home, Ok(String::new()));
        assert!(overlapping[0].starts_with("FAIL "));
    }

    #[test]
    fn ssh_files_take_no_settings_from_the_api() {
        let endpoint = |host: &str, username: &str| SshEndpoint {
            host: host.to_string(),
            port: 22,
            username: username.to_string(),
        };
        let valid = |endpoint| ssh_options("web", Path::new("/pods/web"), &endpoint).is_ok();
        assert!(valid(endpoint("203.0.113.7", "root")));
        assert!(!valid(endpoint("host\n  ProxyCommand x", "root")));
        assert!(!valid(endpoint("-oProxyCommand=x", "root")));
        assert!(!valid(endpoint("host", "root ProxyCommand x")));

        assert_eq!(
            parse_host_key("ssh-ed25519 AAAA+/= root@host\n").as_deref(),
            Some("ssh-ed25519 AAAA+/=")
        );
        assert_eq!(parse_host_key("ssh-rsa AAAA root@host\n"), None);
    }
}
