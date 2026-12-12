//! Minimal client for the parts of the Runpod REST API v2 the pod bridge uses.

use reqwest::Method;
use reqwest::blocking;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::logging::format_timestamp;

pub(crate) const API_URL: &str = "https://api.runpod.io/v2";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
const RESPONSE_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum Error {
    /// The host's key file is missing or unusable; nothing was sent.
    Key(String),
    /// No usable answer: the request may or may not have taken effect.
    Network(String),
    Api {
        status: u16,
        detail: String,
    },
}

impl Error {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Api { status: 404, .. })
    }

    /// The request may have taken effect although no answer arrived.
    pub fn is_unanswered(&self) -> bool {
        matches!(self, Error::Network(_) | Error::Api { status: 500.., .. })
    }

    pub fn is_forbidden(&self) -> bool {
        matches!(self, Error::Api { status: 403, .. })
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Key(message) => formatter.write_str(message),
            Error::Network(message) => write!(formatter, "could not reach Runpod: {message}"),
            Error::Api { status, detail } => write!(formatter, "Runpod: {detail} (HTTP {status})"),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Pod {
    pub id: String,
    pub name: String,
    pub status: String,
    /// Hourly compute rate in USD, reported in every status.
    #[serde(default)]
    pub cost: Option<f64>,
    #[serde(default)]
    pub ssh: Option<PodSsh>,
}

impl Pod {
    /// Stopped for good: pods are never resumed, so this one is finished.
    pub fn is_over(&self) -> bool {
        matches!(self.status.as_str(), "EXITED" | "ERROR" | "TERMINATED")
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct PodSsh {
    #[serde(default)]
    pub direct: Option<SshEndpoint>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct SshEndpoint {
    pub host: String,
    pub port: u16,
    pub username: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Gpu {
    pub id: String,
    pub name: String,
    /// VRAM in GB.
    pub memory: u32,
    pub secure: bool,
    pub price: GpuPrice,
    pub max_count: GpuMaxCount,
    #[serde(default)]
    pub availability: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GpuPrice {
    pub secure: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GpuMaxCount {
    pub secure: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Cpu {
    pub id: String,
    pub name: String,
    pub vcpu: VcpuRange,
    pub ram_gb_per_vcpu: f64,
    pub max_container_disk_gb_per_vcpu: u32,
    pub price: CpuPrice,
    #[serde(default)]
    pub availability: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct VcpuRange {
    pub min: u32,
    pub max: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CpuPrice {
    pub secure_per_vcpu: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExecResult {
    pub stdout: String,
    pub exit_code: Option<i32>,
}

pub(crate) struct Client {
    base: String,
    key_file: PathBuf,
    http: blocking::Client,
}

impl Client {
    pub fn new(base: &str, key_file: &Path) -> Result<Self, String> {
        let http = blocking::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .redirect(Policy::none())
            .user_agent("claude-sandbox")
            .build()
            .map_err(|error| format!("could not create the Runpod HTTP client: {error}"))?;
        Ok(Self {
            base: base.to_string(),
            key_file: key_file.to_path_buf(),
            http,
        })
    }

    /// Read on every request, so a key added or replaced while the bridge runs
    /// takes effect without a relaunch.
    pub fn key(&self) -> Result<String, String> {
        let path = self.key_file.display();
        let metadata = fs::metadata(&self.key_file).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                format!("{path} is missing; create it with your Runpod API key in it")
            }
            _ => format!("could not read {path}: {error}"),
        })?;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{path} can be read by other users; run `chmod 600 {path}`"
            ));
        }
        let key = fs::read_to_string(&self.key_file)
            .map_err(|error| format!("could not read {path}: {error}"))?;
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(format!("{path} does not contain a Runpod API key"));
        }
        Ok(key.to_string())
    }

    fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, Error> {
        let key = self.key().map_err(Error::Key)?;
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(key);
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.to_string());
        }
        let network = |error: String| Error::Network(error);
        let response = request
            .send()
            .map_err(|error| network(error.without_url().to_string()))?;
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        response
            .take(RESPONSE_LIMIT)
            .read_to_end(&mut bytes)
            .map_err(|error| network(error.to_string()))?;
        let value = serde_json::from_slice::<Value>(&bytes);
        if !(200..300).contains(&status) {
            let detail = value
                .ok()
                .and_then(|value| value.get("detail")?.as_str().map(str::to_string))
                .unwrap_or_else(|| "request failed".to_string());
            return Err(Error::Api { status, detail });
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        value.map_err(|error| network(format!("unreadable answer: {error}")))
    }

    fn fetch<T: for<'de> Deserialize<'de>>(&self, path: &str, field: &str) -> Result<T, Error> {
        parse(take(self.call(Method::GET, path, None)?, field))
    }

    pub fn pods(&self) -> Result<Vec<Pod>, Error> {
        parse(Value::Array(self.raw_pods()?))
    }

    pub fn raw_pods(&self) -> Result<Vec<Value>, Error> {
        let mut pods = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let path = match &cursor {
                Some(cursor) => format!("/pods?cursor={}", percent_encode(cursor)),
                None => "/pods".to_string(),
            };
            let value = self.call(Method::GET, &path, None)?;
            let page = &value["pagination"];
            let next = page["nextCursor"].as_str().map(str::to_string);
            let more = page["hasNextPage"] == json!(true) && next.is_some() && next != cursor;
            pods.extend(parse::<Vec<Value>>(take(value, "pods"))?);
            if !more {
                return Ok(pods);
            }
            cursor = next;
        }
    }

    pub fn pod(&self, id: &str) -> Result<Pod, Error> {
        parse(self.call(Method::GET, &format!("/pods/{id}"), None)?)
    }

    pub fn create_pod(&self, body: Value) -> Result<Pod, Error> {
        parse(self.call(Method::POST, "/pods", Some(body))?)
    }

    /// Deletes a pod; one that no longer exists counts as deleted.
    pub fn delete_pod(&self, id: &str) -> Result<(), Error> {
        match self.call(Method::DELETE, &format!("/pods/{id}"), None) {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn set_stop_at(&self, id: &str, at: u64) -> Result<(), Error> {
        let body = json!({ "stopAt": format_timestamp(at) });
        self.call(Method::PATCH, &format!("/pods/{id}"), Some(body))
            .map(|_| ())
    }

    pub fn exec(&self, id: &str, command: &[&str]) -> Result<ExecResult, Error> {
        let body = json!({ "command": command, "timeoutSeconds": 10 });
        parse(self.call(Method::POST, &format!("/pods/{id}/exec"), Some(body))?)
    }

    pub fn gpus(&self) -> Result<Vec<Gpu>, Error> {
        self.fetch(
            "/catalog/gpus?include=AVAILABILITY&product=POD&cloud=SECURE",
            "gpus",
        )
    }

    pub fn cpus(&self) -> Result<Vec<Cpu>, Error> {
        self.fetch("/catalog/cpus?include=AVAILABILITY&product=POD", "cpus")
    }

    /// Whether the key may change pods. Runpod checks the scope before the pod
    /// exists, so a made-up id tells the two apart without touching anything.
    pub fn can_write_pods(&self) -> Result<bool, Error> {
        match self.call(
            Method::PATCH,
            "/pods/claudesandboxcheck",
            Some(json!({ "stopAt": null })),
        ) {
            Err(error) if error.is_not_found() => Ok(true),
            Err(error) if error.is_forbidden() => Ok(false),
            Err(error) => Err(error),
            Ok(_) => Ok(true),
        }
    }
}

/// The field of an answer, or null when the answer has another shape.
fn take(mut value: Value, field: &str) -> Value {
    value.get_mut(field).map(Value::take).unwrap_or_default()
}

fn parse<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value)
        .map_err(|error| Error::Network(format!("unexpected answer: {error}")))
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}
