//! Binds the managed datastores to one of this host's Tailscale addresses.

use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, EnvPolicy, LeaderExit, LookupMode, ProviderEnvironment,
    RunOutcome, RunSpec, StopLadder, resolve_executable, run,
};
use gobby_core::local_api_key::{is_local, publish_bootstrap_expecting, read_regular_bootstrap};
use serde_json::Value;
use serde_yaml::Value as Yaml;

use crate::bootstrap_file;
use crate::services::Services;
use crate::services::docker_guard::value;
use crate::services::environment::Hub;
use crate::services::lock::{self, ServicesLock};

const TAILSCALE_LIMIT: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(1);
/// The bootstrap keys that an exposure changes.
const BINDING: [&str; 2] = ["services_bind_address", "hub"];

/// The hub settings that tell clients where the datastores are.
pub trait SharedEndpoints: Hub {
    /// Stores the endpoints that [`endpoints`] makes for `host`, all of them or none.
    fn publish(&self, host: &str) -> impl Future<Output = Result<(), String>> + Send;
}

#[derive(Debug, PartialEq, Eq)]
pub struct Exposed {
    pub bind: Ipv4Addr,
    pub host: String,
}

/// Accepts loopback, or an IPv4 address that `tailscale` names as this host's.
pub async fn validate_bind(
    value: &str,
    environment: &ProviderEnvironment,
    cancel: &CancelSignal,
) -> Result<Ipv4Addr, String> {
    let address = match value.trim().parse() {
        Ok(IpAddr::V4(address)) => address,
        Ok(IpAddr::V6(_)) => return Err("--bind accepts IPv4 only".into()),
        Err(_) => return Err("--bind must be an IPv4 address".into()),
    };
    if address.is_unspecified() {
        return Err("--bind cannot use wildcard address 0.0.0.0".into());
    }
    if address.is_loopback()
        || tailscale_addresses(environment, cancel)
            .await
            .contains(&address)
    {
        return Ok(address);
    }
    Err("--bind must be loopback or a concrete IPv4 address assigned to local Tailscale".into())
}

/// A tailscale that is missing, fails or does not answer in time names no address.
async fn tailscale_addresses(
    environment: &ProviderEnvironment,
    cancel: &CancelSignal,
) -> Vec<Ipv4Addr> {
    let Some(program) = resolve_executable(
        OsStr::new("tailscale"),
        Path::new("."),
        value(environment, "PATH"),
        LookupMode::AbsolutePathOnly,
    ) else {
        return Vec::new();
    };
    let policy = EnvPolicy::Inherit {
        remove: &[],
        overlay: ProviderEnvironment::new(),
    };
    let spec = RunSpec {
        child: ChildSpec::new(program, std::env::temp_dir())
            .args(["ip", "-4"].map(OsString::from))
            .env(environment.clone(), policy)
            .stop(StopLadder::graceful(STOP_GRACE, STOP_GRACE)),
        stdin: None,
        stdout: Capture::Tail(4096),
        stderr: Capture::Tail(4096),
        leader_exit: LeaderExit::AwaitEof,
    };
    match run(spec, Instant::now() + TAILSCALE_LIMIT, cancel.clone()).await {
        RunOutcome::Exited {
            code: 0, capture, ..
        } => String::from_utf8_lossy(&capture.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect(),
        _ => Vec::new(),
    }
}

/// The DNS name that clients dial, in lower-case ASCII.
pub fn validate_host(value: &str) -> Result<String, String> {
    const ADDRESS: &str = "--host must be a DNS name, not an IP address";
    const INVALID: &str = "--host is not a valid DNS name";
    let name = value.trim().trim_end_matches('.');
    if name.is_empty() || name.contains('*') {
        return Err("--host must be a concrete DNS name".into());
    }
    if name.parse::<IpAddr>().is_ok() {
        return Err(ADDRESS.into());
    }
    let ascii = if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        // A URL's other parts have ASCII delimiters, so without those the text is only a host.
        if name.contains(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric() && !"-.".contains(c))
        {
            return Err(INVALID.into());
        }
        let url = reqwest::Url::parse(&format!("http://{name}/")).map_err(|_| INVALID)?;
        url.host_str().ok_or(INVALID)?.to_owned()
    };
    if ascii.parse::<IpAddr>().is_ok() {
        return Err(ADDRESS.into());
    }
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if ascii.len() > 253 || !ascii.split('.').all(label) {
        return Err(INVALID.into());
    }
    Ok(ascii)
}

/// The settings to store for `host`. `qdrant_port` is the stored `databases.qdrant.port`.
pub fn endpoints(
    host: &str,
    qdrant_port: Option<&Value>,
) -> Result<[(&'static str, String); 3], String> {
    let port = match qdrant_port {
        None | Some(Value::Null) => Some(6333),
        Some(Value::Number(number)) => number.as_u64().and_then(|port| u16::try_from(port).ok()),
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(_) => None,
    }
    .filter(|port| *port != 0)
    .ok_or("stored datastore port is invalid")?;
    Ok([
        ("databases.published_host", host.to_owned()),
        ("databases.qdrant.url", format!("http://{host}:{port}")),
        ("databases.falkordb.host", host.to_owned()),
    ])
}

/// Binds the services to `bind`, starts them, and then publishes `host`. After a failure the
/// earlier bind and the earlier state of the services come back.
pub async fn expose(
    services: &Services,
    hub: &impl SharedEndpoints,
    bind: &str,
    host: &str,
    cancel: &CancelSignal,
) -> Result<Exposed, String> {
    let bind = validate_bind(bind, &services.environment, cancel).await?;
    let host = validate_host(host)?;
    let limit = services.limits.lock;
    let held = lock::acquire(&services.home, "datastores expose", limit, cancel).await?;

    let path = gobby_core::bootstrap::runtime_bootstrap_path(&services.home);
    let previous = read_regular_bootstrap(&path).map_err(|error| error.to_string())?;
    if previous.is_empty() {
        return Err(format!(
            "{} is missing; run `gobby install`",
            path.display()
        ));
    }
    if !is_local(&previous) {
        return Err("datastores expose runs only on the local hub".into());
    }
    let earlier = BINDING.map(|key| previous.get(key).cloned());
    let was_running = services.running(cancel).await;
    if cancel.is_cancelled() {
        return Err("Interrupted before the exposure began".into());
    }
    let was_running = was_running.map_err(|reason| {
        format!(
            "Could not tell whether the datastores are running, so nothing was changed: {reason}"
        )
    })?;

    let staged = [Some(Yaml::from(bind.to_string())), Some(Yaml::from(true))];
    let error = match set_binding(services, staged, cancel).await {
        Err(error) => format!("Exposure staging failed: {error}"),
        Ok(()) => match services.start_locked(&held, hub, false, cancel).await {
            Err(error) => format!("Exposure staging failed: {error}"),
            Ok(_) if cancel.is_cancelled() => "Endpoint publication failed: Interrupted".into(),
            Ok(_) => match hub.publish(&host).await {
                Ok(()) => return Ok(Exposed { bind, host }),
                Err(error) => format!("Endpoint publication failed: {error}"),
            },
        },
    };
    let restored = restore(services, &held, hub, earlier, was_running).await;
    Err(format!("{error}; {restored}"))
}

/// Changes only the binding, so that another writer's change of the file stays.
async fn set_binding(
    services: &Services,
    binding: [Option<Yaml>; 2],
    cancel: &CancelSignal,
) -> Result<(), String> {
    let path = gobby_core::bootstrap::runtime_bootstrap_path(&services.home);
    let lock = bootstrap_file::lock(&path, services.limits.lock, cancel).await?;
    let current = read_regular_bootstrap(&path).map_err(|error| error.to_string())?;
    let mut next = current.clone();
    for (key, value) in BINDING.into_iter().zip(binding) {
        match value {
            Some(value) => next.insert(Yaml::from(key), value),
            None => next.shift_remove(key),
        };
    }
    publish_bootstrap_expecting(&lock, &path, &next, &current).map_err(|error| error.to_string())
}

/// Runs to its end even when the exposure was interrupted.
async fn restore(
    services: &Services,
    held: &ServicesLock,
    hub: &impl Hub,
    earlier: [Option<Yaml>; 2],
    was_running: bool,
) -> String {
    let cancel = CancelSignal::new();
    if let Err(error) = set_binding(services, earlier, &cancel).await {
        return format!("rollback failed to restore the prior bind: {error}");
    }
    if was_running {
        return match services.start_locked(held, hub, false, &cancel).await {
            Ok(_) => "prior bind and running compose state restored".into(),
            Err(error) => format!("rollback failed to restart prior compose state: {error}"),
        };
    }
    let Err(error) = services.stop_locked(held, &cancel).await else {
        return "prior bind and stopped compose state restored".into();
    };
    if services.running(&cancel).await == Ok(false) {
        return "prior bind restored; compose was already stopped".into();
    }
    format!("prior bind restored; rollback failed to stop the datastores: {error}")
}
