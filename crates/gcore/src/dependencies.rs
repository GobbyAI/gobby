//! The external programs that Gobby needs, and the versions it accepts.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

mod impeccable;
mod node_tools;
mod ocr;

pub use ocr::status as ocr_dependency_status;

const REQUIRED_ORDER: &[&str] = &["git", "node", "srt", "ocr", "impeccable", "docker_compose"];

/// Inputs for collection from one installation. `srt` is supplied by the daemon's verifier.
#[derive(Clone)]
pub struct DependencyOptions {
    pub gobby_home: PathBuf,
    pub search_path: OsString,
    pub managed_services: bool,
    pub srt: Option<DependencyStatus>,
    pub include_ocr: bool,
    pub deadline: Option<Instant>,
}

impl DependencyOptions {
    /// Use the executable search path and Gobby home of the current process.
    pub fn from_environment(managed_services: bool) -> anyhow::Result<Self> {
        Ok(Self {
            gobby_home: crate::gobby_home()?,
            search_path: std::env::var_os("PATH").unwrap_or_default(),
            managed_services,
            srt: None,
            include_ocr: false,
            deadline: None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyState {
    Healthy,
    Missing,
    Outdated,
    #[default]
    Invalid,
    TimedOut,
    Unavailable,
}

/// An individual dependency's read-only status, also used by the SRT status reader.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyStatus {
    pub state: DependencyState,
    pub installed_version: Option<String>,
    pub minimum_version: Option<String>,
    pub expected_version: Option<String>,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
}

impl DependencyStatus {
    fn timed_out(name: &str) -> Self {
        Self {
            state: DependencyState::TimedOut,
            error: Some(format!(
                "{name} probe did not finish before the status deadline"
            )),
            ..Self::default()
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DependencyServices {
    pub docker: DependencyStatus,
    pub docker_compose: DependencyStatus,
    pub docker_running: bool,
    pub managed_local_services: bool,
}

#[derive(Debug, Serialize)]
pub struct DependencyReport {
    pub required: BTreeMap<&'static str, DependencyStatus>,
    pub optional: BTreeMap<&'static str, DependencyStatus>,
    pub services: DependencyServices,
    pub timed_out: Vec<&'static str>,
}

pub fn unsupported_platform_error() -> Option<&'static str> {
    cfg!(windows).then_some(
        "Native Windows is unsupported. Install WSL 2 with `wsl --install`, then install and run Gobby inside WSL.",
    )
}

/// Inspect only. The absolute deadline also bounds how long collection waits for file probes.
pub fn collect_dependency_report(options: &DependencyOptions) -> DependencyReport {
    type Probe = fn(&DependencyOptions) -> DependencyStatus;
    let mut probes: Vec<(&'static str, Probe)> =
        vec![("git", node_tools::git), ("node", node_tools::node)];
    if options.include_ocr {
        probes.push(("ocr", ocr::status));
    }
    probes.extend([
        ("impeccable", impeccable::status as Probe),
        ("docker_compose", node_tools::docker_compose),
        ("tailscale", node_tools::tailscale),
        ("docker", node_tools::docker),
        ("docker_running", node_tools::docker_running),
    ]);
    let shared = Arc::new(options.clone());
    let (sender, receiver) = mpsc::channel();
    for &(name, probe) in &probes {
        let options = Arc::clone(&shared);
        let sender = sender.clone();
        // If a probe thread cannot start, the missing result below becomes unavailable.
        let _ = thread::Builder::new().spawn(move || {
            let status = probe(&options);
            let _ = sender.send((name, status, Instant::now()));
        });
    }
    drop(sender);

    let mut results = BTreeMap::new();
    loop {
        let next = match options.deadline {
            Some(deadline) => receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok(),
            None => receiver.recv().ok(),
        };
        let Some((name, status, completed)) = next else {
            break;
        };
        if options
            .deadline
            .is_none_or(|deadline| completed <= deadline)
        {
            results.insert(name, status);
        }
    }

    let mut timed_out = Vec::new();
    for (name, _) in probes {
        let status = results.entry(name).or_insert_with(|| {
            if options
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return DependencyStatus::timed_out(name);
            }
            DependencyStatus {
                state: DependencyState::Unavailable,
                error: Some(format!("{name} probe unavailable")),
                ..DependencyStatus::default()
            }
        });
        if status.state == DependencyState::TimedOut {
            timed_out.push(name);
        }
    }
    let services = DependencyServices {
        docker: results.remove("docker").unwrap_or_default(),
        docker_compose: results.get("docker_compose").cloned().unwrap_or_default(),
        docker_running: results
            .remove("docker_running")
            .is_some_and(|row| row.state == DependencyState::Healthy),
        managed_local_services: options.managed_services,
    };
    let optional = results.remove_entry("tailscale").into_iter().collect();
    if !options.managed_services {
        results.remove("docker_compose");
    }
    if let Some(srt) = &options.srt {
        if srt.state == DependencyState::TimedOut {
            timed_out.push("srt");
        }
        results.insert("srt", srt.clone());
    }
    DependencyReport {
        required: results,
        optional,
        services,
        timed_out,
    }
}

/// Preserve the preflight's diagnostic order independently of probe completion order.
pub fn required_dependency_errors(report: &DependencyReport) -> Vec<String> {
    REQUIRED_ORDER
        .iter()
        .filter_map(|&key| report.required.get(key))
        .filter(|row| row.state != DependencyState::Healthy)
        .map(|row| {
            row.error
                .clone()
                .unwrap_or_else(|| "Required dependency is unhealthy.".to_owned())
        })
        .collect()
}

fn read_json(path: &Path) -> Option<Value> {
    if !path.is_file() {
        return None;
    }
    serde_json::from_reader(File::open(path).ok()?).ok()
}

fn file_sha256(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    let mut hex = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(hex, "{byte:02x}").ok()?;
    }
    Some(hex)
}

fn is_executable(path: &Path) -> bool {
    if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    #[cfg(unix)]
    return rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok();
    #[cfg(not(unix))]
    true
}
