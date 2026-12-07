//! The Antigravity CLI version gate. `publish` probes the installed binary and records the
//! result; `peek` returns the recorded result, or the unpublished record before any probe.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, UNIX_EPOCH};

use tokio::sync::Mutex;

use crate::AiState;

/// The oldest supported Antigravity CLI version.
pub const REQUIRED_VERSION: &str = "1.1.18";

/// The reason the record carries before the first probe.
pub const UNPUBLISHED_REASON: &str = "version probe has not run";

/// Python's `AgySupportRecord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionEvidence {
    pub installed_version: Option<String>,
    pub required_version: String,
    pub supported: bool,
    pub reason: String,
    pub identity: Option<ExecutableIdentity>,
}

/// The resolved binary the probe ran, as Python's `ExecutableIdentity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutableIdentity {
    pub path: PathBuf,
    pub volume: u64,
    pub file: u64,
    pub size: u64,
    pub mtime_ns: i128,
}

#[derive(Default)]
pub(crate) struct VersionGate {
    probe: Mutex<()>,
    published: RwLock<Option<VersionEvidence>>,
}

/// Coalesce concurrent probes for the current binary and publish only stable evidence.
pub async fn publish(state: &AiState) {
    let _probe = state.version_gate.probe.lock().await;
    let before = identity(state);
    if published(state).is_some_and(|record| record.identity == before) {
        return;
    }

    let output = match before.as_ref().and_then(|identity| identity.path.to_str()) {
        Some(path) => state
            .host()
            .run(&[path, "--version"], Duration::from_secs(10))
            .await
            .ok()
            .filter(|output| output.code == Some(0))
            .and_then(|output| {
                [output.stdout, output.stderr]
                    .into_iter()
                    .find(|text| !text.trim().is_empty())
            }),
        None => None,
    };
    if identity(state) != before {
        return;
    }

    let installed = output.as_deref().and_then(version_label);
    let supported = installed
        .is_some_and(|installed| version_parts(installed) >= version_parts(REQUIRED_VERSION));
    let reason = if supported {
        format!(
            "Antigravity {} meets required version {REQUIRED_VERSION}.",
            installed.unwrap_or_default()
        )
    } else {
        let label = installed.unwrap_or(if output.is_some() {
            "unparseable"
        } else {
            "none"
        });
        format!(
            "Installed Antigravity version {label} does not meet required version {REQUIRED_VERSION}."
        )
    };
    let mut slot = state
        .version_gate
        .published
        .write()
        .expect("version evidence lock");
    *slot = Some(VersionEvidence {
        installed_version: installed.map(str::to_owned),
        required_version: REQUIRED_VERSION.to_owned(),
        supported,
        reason,
        identity: before,
    });
}

/// The published record, or a sentinel if the current binary lacks matching evidence.
pub fn peek(state: &AiState) -> VersionEvidence {
    let reason = match published(state) {
        Some(record) if record.identity == identity(state) => return record,
        Some(_) => "Antigravity binary changed; revalidating",
        None => UNPUBLISHED_REASON,
    };
    VersionEvidence {
        installed_version: None,
        required_version: REQUIRED_VERSION.to_owned(),
        supported: false,
        reason: reason.to_owned(),
        identity: None,
    }
}

fn published(state: &AiState) -> Option<VersionEvidence> {
    state
        .version_gate
        .published
        .read()
        .expect("version evidence lock")
        .clone()
}

fn identity(state: &AiState) -> Option<ExecutableIdentity> {
    let path = state.host().which("agy")?.canonicalize().ok()?;
    let (metadata, volume, file) = file_metadata(&path)?;
    let modified = metadata.modified().ok()?;
    let mtime_ns = match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).ok()?,
        Err(error) => -i128::try_from(error.duration().as_nanos()).ok()?,
    };
    Some(ExecutableIdentity {
        path,
        volume,
        file,
        size: metadata.len(),
        mtime_ns,
    })
}

#[cfg(unix)]
fn file_metadata(path: &Path) -> Option<(fs::Metadata, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).ok()?;
    let (volume, file) = (metadata.dev(), metadata.ino());
    Some((metadata, volume, file))
}

#[cfg(windows)]
fn file_metadata(path: &Path) -> Option<(fs::Metadata, u64, u64)> {
    let handle = winapi_util::Handle::from_path(path).ok()?;
    let info = winapi_util::file::information(&handle).ok()?;
    Some((
        handle.as_file().metadata().ok()?,
        info.volume_serial_number(),
        info.file_index(),
    ))
}

fn version_label(output: &str) -> Option<&str> {
    output
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .flat_map(|run| run.split(".."))
        .find_map(|run| {
            let run = run.trim_start_matches('.');
            let mut digits = run.split('.');
            let (major, minor, patch) = (digits.next()?, digits.next()?, digits.next()?);
            (!patch.is_empty()).then(|| &run[..major.len() + minor.len() + patch.len() + 2])
        })
}

fn version_parts(label: &str) -> [u64; 3] {
    let mut parts = label.split('.');
    std::array::from_fn(|_| parts.next().unwrap_or_default().parse().unwrap_or(u64::MAX))
}
