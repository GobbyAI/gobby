//! The installed native binary set's coherence view, as Python's
//! `collect_installed_binary_set` builds it (`src/gobby/storage/schema_divergence.py:73-157`)
//! with the member probe of `src/gobby/install/bin_set_coherence.py:44-115` and the identity
//! contract of `src/gobby/storage/schema_identity_pin.py:18-49`. The texts are Python's.
//!
//! Probes are blocking child processes; an async caller runs [`collect`] on a blocking thread.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

pub mod promotion;

/// The coherent set's members, in Python's `SET_MEMBERS` order.
pub const SET_MEMBERS: [&str; 3] = ["gcode", "gdaemon", "ghook"];
/// The installed set's schema identity pin under the bin directory.
pub const IDENTITY_STAMP_NAME: &str = ".gdaemon-schema-identity.json";
/// The remedy every set refusal ends with.
pub const REBUILD_REMEDY: &str = "rebuild and install all three together";
/// Each member probe's bound (`bin_set_coherence.py:45`).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// [`probe_member`]'s bound in unit tests. Their fixtures are freshly written scripts, and macOS
/// can stall a new executable's first exec for minutes while syspolicyd assesses it. The tests
/// that prove the bound itself call [`probe_member_within`] with their own.
#[cfg(test)]
const TEST_PROBE_TIMEOUT: Duration = Duration::from_secs(180);
/// The most of each of a probe's stdout and stderr that is kept (D124 (5)); the rest is drained.
pub const OUTPUT_LIMIT: usize = 64 * 1024;

const INTEGER_FIELDS: [&str; 3] = ["runner_protocol", "baseline_version", "latest_version"];
const STRING_FIELDS: [&str; 3] = ["baseline_checksum", "latest_checksum", "assets_root_hash"];
/// How often a running probe is polled for its exit.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A validated schema identity: exactly Python's six fields, ordered by key.
pub type Identity = BTreeMap<String, Value>;

/// One installed member whose embedded identity does not match the pin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mismatch {
    pub member: String,
    pub identity: Identity,
}

/// The read-only coherence view of the installed set.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InstalledSet {
    pub pin_identity: Option<Identity>,
    pub mismatches: Vec<Mismatch>,
    /// Members whose probe failed, with the probe's own reason.
    pub unreadable_members: Vec<(String, String)>,
    pub pin_error: Option<String>,
}

impl InstalledSet {
    /// True when a member disagrees with the pin, a member is unreadable, or the pin is.
    pub fn mixed(&self) -> bool {
        !self.mismatches.is_empty()
            || !self.unreadable_members.is_empty()
            || self.pin_error.is_some()
    }

    /// The set mismatch with every affected member and identity.
    pub fn describe(&self) -> String {
        let pin = render_identity(self.pin_identity.as_ref());
        let mut details: Vec<String> = self
            .mismatches
            .iter()
            .map(|mismatch| {
                format!(
                    "{} identity {}; installed pin {pin}",
                    mismatch.member,
                    render_identity(Some(&mismatch.identity))
                )
            })
            .collect();
        details.extend(
            self.unreadable_members
                .iter()
                .map(|(member, reason)| format!("{member} identity unreadable: {reason}")),
        );
        details.extend(self.pin_error.iter().cloned());
        format!("mixed installed binary set: {}", details.join("; "))
    }

    /// `"{describe}; {REBUILD_REMEDY}"` for a mixed set, else `None`
    /// (`binary_set_apply_refusal`).
    pub fn refusal(&self) -> Option<String> {
        self.mixed()
            .then(|| format!("{}; {REBUILD_REMEDY}", self.describe()))
    }
}

/// Narrows a parsed `schema version --json` payload to the identity contract
/// (`validate_identity`): an object with exactly the six fields, the integer ones integers
/// (never booleans) and the string ones non-empty strings.
pub fn validate_identity(parsed: &Value) -> Result<Identity, String> {
    let Value::Object(values) = parsed else {
        return Err("gdaemon schema identity must be a JSON object".to_owned());
    };
    let mut expected: Vec<&str> = INTEGER_FIELDS
        .iter()
        .chain(&STRING_FIELDS)
        .copied()
        .collect();
    expected.sort_unstable();
    if values.len() != expected.len() || !expected.iter().all(|field| values.contains_key(*field)) {
        let listed: Vec<String> = expected.iter().map(|field| format!("'{field}'")).collect();
        return Err(format!(
            "gdaemon schema identity must contain exactly [{}]",
            listed.join(", ")
        ));
    }
    let mut identity = Identity::new();
    for field in INTEGER_FIELDS {
        let value = &values[field];
        if !(value.is_i64() || value.is_u64()) {
            return Err(format!(
                "gdaemon schema identity field {field} must be an integer"
            ));
        }
        identity.insert(field.to_owned(), value.clone());
    }
    for field in STRING_FIELDS {
        let value = &values[field];
        if !value.as_str().is_some_and(|text| !text.is_empty()) {
            return Err(format!(
                "gdaemon schema identity field {field} must be a string"
            ));
        }
        identity.insert(field.to_owned(), value.clone());
    }
    Ok(identity)
}

/// `v{latest_version} {compact sorted JSON}`, or `unreadable` (`schema_divergence.py:160-164`).
pub fn render_identity(identity: Option<&Identity>) -> String {
    let Some(identity) = identity else {
        return "unreadable".to_owned();
    };
    let latest = identity
        .get("latest_version")
        .map_or_else(String::new, Value::to_string);
    let contract = serde_json::to_string(identity).unwrap_or_default();
    format!("v{latest} {contract}")
}

/// The platform's executable name for a member (`native_bin_name`).
pub fn native_bin_name(name: &str) -> String {
    if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// The managed native binary directory, as Python's `native_bin_dir`: `GOBBY_NATIVE_BIN_DIR`
/// when it is set and not empty, else `.gobby/bin` under the user's home. `None` without a home.
pub fn native_bin_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| native_bin_dir_for(&home))
}

/// [`native_bin_dir`] for the user whose home is `user_home`.
pub fn native_bin_dir_for(user_home: &Path) -> PathBuf {
    std::env::var_os("GOBBY_NATIVE_BIN_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| user_home.join(".gobby").join("bin"), PathBuf::from)
}

/// Probes one member's embedded schema identity under [`PROBE_TIMEOUT`].
pub fn probe_member(binary: &Path, member: &str) -> Result<Identity, String> {
    #[cfg(not(test))]
    let timeout = PROBE_TIMEOUT;
    #[cfg(test)]
    let timeout = TEST_PROBE_TIMEOUT;
    probe_member_within(binary, member, timeout)
}

/// Probes the installed members under `bin_dir` and compares them with the pin. A member that
/// is not installed is skipped; with none installed the set is not mixed.
pub fn collect(bin_dir: &Path) -> InstalledSet {
    let installed: Vec<(&str, std::path::PathBuf)> = SET_MEMBERS
        .iter()
        .map(|member| (*member, bin_dir.join(native_bin_name(member))))
        .filter(|(_, binary)| binary.is_file())
        .collect();
    if installed.is_empty() {
        return InstalledSet::default();
    }
    let pin = match read_pin(&bin_dir.join(IDENTITY_STAMP_NAME)) {
        Ok(pin) => pin,
        Err(error) => {
            return InstalledSet {
                pin_error: Some(format!(
                    "installed schema identity pin is unreadable: {error}"
                )),
                ..InstalledSet::default()
            };
        }
    };
    let mut view = InstalledSet::default();
    for (member, binary) in installed {
        match probe_member(&binary, member) {
            Ok(identity) if identity != pin => view.mismatches.push(Mismatch {
                member: member.to_owned(),
                identity,
            }),
            Ok(_) => {}
            Err(reason) => view.unreadable_members.push((member.to_owned(), reason)),
        }
    }
    view.pin_identity = Some(pin);
    view
}

fn read_pin(stamp: &Path) -> Result<Identity, String> {
    let text = std::fs::read_to_string(stamp).map_err(|error| error.to_string())?;
    let parsed: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    validate_identity(&parsed)
}

/// [`probe_member`] under `timeout`: the member runs with its probe arguments, inherited
/// environment and a null stdin; it is killed at the bound.
fn probe_member_within(binary: &Path, member: &str, timeout: Duration) -> Result<Identity, String> {
    if !SET_MEMBERS.contains(&member) {
        return Err(format!("unknown workspace binary set member: {member}"));
    }
    let arguments: &[&str] = if member == "gdaemon" {
        &["schema", "version", "--json"]
    } else {
        &["schema-identity", "--json"]
    };
    let timed_out = || {
        format!(
            "{member} schema identity probe timed out after {} seconds",
            timeout.as_secs()
        )
    };
    let mut command = Command::new(binary);
    command.args(arguments);
    let Output {
        status,
        stdout,
        stderr,
    } = capture_probe(command, timeout).map_err(|error| match error {
        ProbeError::Launch(error) => {
            format!("failed to launch {member} schema identity probe: {error}")
        }
        ProbeError::Wait(error) => format!("{member} schema identity probe wait failed: {error}"),
        ProbeError::TimedOut => timed_out(),
        ProbeError::OutputTimedOut => format!("{} waiting for its output to close", timed_out()),
    })?;
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    if !status.success() {
        let detail = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|text| !text.is_empty())
            .map_or_else(|| format!("exit {}", exit_code(status)), str::to_owned);
        return Err(format!("{member} schema identity probe failed: {detail}"));
    }
    let invalid = |reason: String| {
        format!("{member} schema identity probe returned an invalid contract: {reason}")
    };
    let parsed: Value =
        serde_json::from_str(&stdout).map_err(|error| invalid(error.to_string()))?;
    validate_identity(&parsed).map_err(invalid)
}

enum ProbeError {
    Launch(io::Error),
    Wait(io::Error),
    TimedOut,
    OutputTimedOut,
}

fn capture_probe(command: Command, timeout: Duration) -> Result<Output, ProbeError> {
    capture_probe_with_stdout_limit(command, timeout, OUTPUT_LIMIT)
}

fn capture_probe_with_stdout_limit(
    mut command: Command,
    timeout: Duration,
    stdout_limit: usize,
) -> Result<Output, ProbeError> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(ProbeError::Launch)?;
    let deadline = Instant::now() + timeout;
    let stdout = drain(child.stdout.take(), stdout_limit);
    let stderr = drain(child.stderr.take(), OUTPUT_LIMIT);
    let status = wait_until(&mut child, deadline)
        .map_err(|error| error.map_or(ProbeError::TimedOut, ProbeError::Wait))?;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let (Ok(stdout), Ok(stderr)) = (
        stdout.recv_timeout(remaining()),
        stderr.recv_timeout(remaining()),
    ) else {
        // A descendant can keep a pipe open after the direct child exits.
        return Err(ProbeError::OutputTimedOut);
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Polls `child` until it exits or `deadline` passes. At the deadline, or when the wait
/// itself fails, it is killed and reaped; `Err(None)` is the deadline, `Err(Some(_))` the
/// failed wait.
fn wait_until(child: &mut Child, deadline: Instant) -> Result<ExitStatus, Option<io::Error>> {
    loop {
        let failed = match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
            Ok(None) => None,
            Err(error) => Some(error),
        };
        let _ = child.kill();
        let _ = child.wait();
        return Err(failed);
    }
}

/// Reads a pipe to its end on its own thread, keeping the first `limit` bytes and
/// discarding the rest, so a chatty child never blocks on a full pipe.
fn drain(pipe: Option<impl Read + Send + 'static>, limit: usize) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut pipe) = pipe {
            let mut buffer = [0_u8; 8192];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        let room = limit.saturating_sub(kept.len());
                        kept.extend_from_slice(&buffer[..read.min(room)]);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        }
        let _ = sender.send(kept);
    });
    receiver
}

/// Python's `returncode`: the exit code, or the negated signal number.
pub fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return -signal;
    }
    status.code().unwrap_or(-1)
}

#[cfg(test)]
#[path = "installed_set/tests.rs"]
mod tests;
