//! The ghook runtime stamp diagnostic that the status and health bodies report, the port
//! of `read_ghook_runtime_diagnostic` (`src/gobby/hooks/runtime_compat.py:92-194`).
//!
//! Named differences at the edges: a version component must fit `u64` and be ASCII digits
//! (Python's `\d+` takes any Unicode digit and any size), surrounding whitespace is
//! Unicode `White_Space` (Python's `str.strip` also strips `\x1c`-`\x1f`), and an integer
//! `schema_version` beyond `u64` reads as malformed.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::family::FamilyContext;
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use serde_json::{Map, Number, Value, json};

/// `SUPPORTED_HOOK_ENVELOPE_SCHEMA_VERSION`.
const SUPPORTED_SCHEMA_VERSION: u64 = 1;
const NOT_JSON: &str = "Runtime stamp is not valid UTF-8 JSON.";
const STAMP_BYTES: u64 = 64 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const READ_DEADLINE: Duration = Duration::from_millis(250);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(5);

struct Observation {
    stamp: HookRuntime,
    expires: Instant,
}

impl Observation {
    fn completed(stamp: HookRuntime, at: Instant, deadline: Instant) -> Option<Self> {
        (at <= deadline).then_some(Self {
            stamp,
            expires: at + MAX_SAMPLE_AGE,
        })
    }

    fn limit_to_read_deadline(&mut self, deadline: Instant) {
        self.expires = self.expires.min(deadline);
    }

    fn is_fresh_at(&self, now: Instant) -> bool {
        now < self.expires
    }
}

/// A process-owned snapshot of the hook runtime stamp shared by both health routes.
pub struct Observer {
    observation: Arc<Mutex<Option<Observation>>>,
    unavailable: HookRuntime,
}

impl Observer {
    /// Start a single reader outside the async runtime. A stalled filesystem call
    /// retains its slot and cannot hold a request or the async runtime's shutdown.
    pub fn start(home: &Path) -> io::Result<Self> {
        Self::start_reader(home, read)
    }

    fn start_reader(
        home: &Path,
        mut read: impl FnMut(&Path) -> HookRuntime + Send + 'static,
    ) -> io::Result<Self> {
        let observation = Arc::new(Mutex::new(None));
        let observer = Self {
            observation,
            unavailable: unreadable(stamp_path(home), ErrorKind::Other),
        };
        let slot = Arc::downgrade(&observer.observation);
        let home = home.to_owned();
        let reader = std::thread::Builder::new()
            .name("hook-stamp-observer".into())
            .spawn(move || {
                while let Some(observation) = slot.upgrade() {
                    let deadline = Instant::now() + READ_DEADLINE;
                    if let Some(sample) = observation
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_mut()
                    {
                        // Allow idle scheduling jitter, but expire a running read promptly.
                        sample.limit_to_read_deadline(deadline);
                    }
                    drop(observation);
                    let stamp = read(&home);
                    let completed = Instant::now();
                    let Some(observation) = slot.upgrade() else {
                        break;
                    };
                    let sample = Observation::completed(stamp, completed, deadline);
                    *observation
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = sample;
                    drop(observation);
                    std::thread::sleep(REFRESH_INTERVAL);
                }
            })?;
        // The worker owns no snapshot receiver. Dropping the last receiver ends
        // the loop after its current read; a wedged syscall cannot delay shutdown.
        drop(reader);
        Ok(observer)
    }

    /// Read the latest timely observation without touching the filesystem.
    #[must_use]
    pub fn snapshot(&self) -> HookRuntime {
        let observed = self
            .observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        observed
            .as_ref()
            .filter(|sample| sample.is_fresh_at(Instant::now()))
            .map_or_else(|| self.unavailable.clone(), |sample| sample.stamp.clone())
    }
}

#[cfg(test)]
#[path = "hook_runtime/tests.rs"]
mod tests;

/// Read the process snapshot, using a fixed diagnostic before the first observation.
#[must_use]
pub fn snapshot(ctx: &FamilyContext) -> HookRuntime {
    ctx.extension::<Observer>().map_or_else(
        || unreadable(stamp_path(ctx.home()), ErrorKind::Other),
        |observer| observer.snapshot(),
    )
}

/// `GhookRuntimeState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Absent,
    Compatible,
    Malformed,
    SchemaMismatch,
    StaleVersion,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Compatible => "compatible",
            Self::Malformed => "malformed",
            Self::SchemaMismatch => "schema_mismatch",
            Self::StaleVersion => "stale_version",
        }
    }
}

/// One read of `$GOBBY_HOME/bin/.ghook-runtime.json` and its compatibility decision.
#[derive(Clone, Debug)]
pub struct HookRuntime {
    state: State,
    stamp_path: PathBuf,
    detail: String,
    schema_version: Option<Number>,
    ghook_version: Option<String>,
    response_capability: Option<String>,
}

impl HookRuntime {
    /// Whether the state degrades health: every state but absent and compatible.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        !matches!(self.state, State::Absent | State::Compatible)
    }

    /// The stable JSON payload Python's `GhookRuntimeDiagnostic.to_dict` returns, in its
    /// key order.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let compatible = match self.state {
            State::Compatible => json!(true),
            State::Absent => Value::Null,
            _ => json!(false),
        };
        let mut payload = Map::new();
        payload.insert("state".into(), json!(self.state.as_str()));
        payload.insert(
            "stamp_path".into(),
            json!(self.stamp_path.to_string_lossy()),
        );
        payload.insert("detail".into(), json!(self.detail));
        payload.insert(
            "expected_schema_version".into(),
            json!(SUPPORTED_SCHEMA_VERSION),
        );
        payload.insert("minimum_ghook_version".into(), json!(minimum_version()));
        payload.insert(
            "schema_version".into(),
            self.schema_version
                .clone()
                .map_or(Value::Null, Value::Number),
        );
        payload.insert("ghook_version".into(), json!(self.ghook_version));
        payload.insert(
            "response_capability".into(),
            json!(self.response_capability),
        );
        payload.insert("compatible".into(), compatible);
        Value::Object(payload)
    }
}

/// `MINIMUM_GHOOK_VERSION_FOR_SUPPORTED_SCHEMA`: the managed ghook pin.
fn minimum_version() -> &'static str {
    MANAGED_BIN_VERSION_PINS
        .iter()
        .find(|pin| pin.name == "ghook")
        .map_or("0.0.0", |pin| pin.version)
}

/// Reads and classifies the stamp under `home` without failing.
#[must_use]
pub fn read(home: &Path) -> HookRuntime {
    let stamp_path = stamp_path(home);
    let diagnostic = |state: State, detail: String| HookRuntime {
        state,
        stamp_path: stamp_path.clone(),
        detail,
        schema_version: None,
        ghook_version: None,
        response_capability: None,
    };
    let bytes = match read_regular_stamp(&stamp_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return diagnostic(
                State::Absent,
                "Runtime stamp is absent; compatibility has not been observed.".into(),
            );
        }
        Err(error) => return unreadable(stamp_path, error.kind()),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return diagnostic(State::Malformed, NOT_JSON.into());
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return diagnostic(State::Malformed, NOT_JSON.into());
    };
    let Value::Object(payload) = payload else {
        return diagnostic(
            State::Malformed,
            "Runtime stamp must contain a JSON object.".into(),
        );
    };

    let schema_version = match payload.get("schema_version") {
        Some(Value::Number(number)) if is_positive_integer(number) => number.clone(),
        _ => {
            return diagnostic(
                State::Malformed,
                "Runtime stamp schema_version must be a positive integer.".into(),
            );
        }
    };
    let ghook_version = match payload.get("ghook_version") {
        Some(Value::String(version)) if parse_version(version).is_some() => {
            version.trim().to_owned()
        }
        _ => {
            let mut malformed = diagnostic(
                State::Malformed,
                "Runtime stamp ghook_version must be a semantic version string.".into(),
            );
            malformed.schema_version = Some(schema_version);
            return malformed;
        }
    };
    let response_capability = match payload.get("response_capability") {
        Some(Value::String(capability)) if !capability.is_empty() => Some(capability.clone()),
        _ => None,
    };

    let (state, detail) = if schema_version.as_u64() != Some(SUPPORTED_SCHEMA_VERSION) {
        (
            State::SchemaMismatch,
            format!(
                "ghook envelope schema {schema_version} does not match daemon schema \
                 {SUPPORTED_SCHEMA_VERSION}."
            ),
        )
    } else if !is_at_least(&ghook_version, minimum_version()) {
        (
            State::StaleVersion,
            format!(
                "ghook {ghook_version} is below the managed minimum {} for envelope schema \
                 {SUPPORTED_SCHEMA_VERSION}.",
                minimum_version()
            ),
        )
    } else {
        (
            State::Compatible,
            "ghook runtime stamp matches the daemon envelope schema and version policy.".into(),
        )
    };
    HookRuntime {
        state,
        stamp_path,
        detail,
        schema_version: Some(schema_version),
        ghook_version: Some(ghook_version),
        response_capability,
    }
}

fn stamp_path(home: &Path) -> PathBuf {
    home.join("bin").join(".ghook-runtime.json")
}

fn unreadable(stamp_path: PathBuf, kind: ErrorKind) -> HookRuntime {
    HookRuntime {
        state: State::Malformed,
        stamp_path,
        detail: format!(
            "Runtime stamp could not be read ({}).",
            python_os_error(kind)
        ),
        schema_version: None,
        ghook_version: None,
        response_capability: None,
    }
}

fn check_stamp_file(metadata: &fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    if metadata.is_dir() {
        return Err(ErrorKind::IsADirectory.into());
    }
    if !metadata.is_file() || metadata.len() > STAMP_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

// The daemon owns the stamp's parent directories. Check the leaf on the opened
// handle as well as before opening, since the path can change between those calls.
fn open_regular_stamp(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    check_stamp_file(&file.metadata()?)?;
    Ok(file)
}

fn read_regular_stamp(path: &Path) -> io::Result<Vec<u8>> {
    check_stamp_file(&fs::symlink_metadata(path)?)?;
    let file = open_regular_stamp(path)?;
    let mut bytes = Vec::new();
    file.take(STAMP_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > STAMP_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// Python's `type(schema_version) is int and schema_version > 0`: JSON booleans are not
/// numbers here, and a float such as `1.0` is not an int.
fn is_positive_integer(number: &Number) -> bool {
    number.as_u64().is_some_and(|value| value > 0)
}

/// The Python `OSError` subclass name for an I/O error kind other than not-found.
fn python_os_error(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::IsADirectory => "IsADirectoryError",
        ErrorKind::NotADirectory => "NotADirectoryError",
        ErrorKind::PermissionDenied => "PermissionError",
        ErrorKind::Interrupted => "InterruptedError",
        _ => "OSError",
    }
}

/// `parse_version_tuple`: `v?(\d+)\.(\d+)\.(\d+)(?:\.(\d+))?(?:[-+].*)?` over the stripped
/// string, the fourth part defaulting to zero. Python's `.` excludes a newline.
fn parse_version(version: &str) -> Option<[u64; 4]> {
    let trimmed = version.trim();
    let mut rest = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let mut parts = [0_u64; 4];
    for (index, part) in parts.iter_mut().take(3).enumerate() {
        if index > 0 {
            rest = rest.strip_prefix('.')?;
        }
        let (value, tail) = digits(rest)?;
        *part = value;
        rest = tail;
    }
    if let Some(tail) = rest.strip_prefix('.') {
        let (value, tail) = digits(tail)?;
        parts[3] = value;
        rest = tail;
    }
    let suffix_ok = rest.is_empty()
        || ((rest.starts_with('-') || rest.starts_with('+')) && !rest.contains('\n'));
    suffix_ok.then_some(parts)
}

/// One or more leading ASCII digits as a number, and the rest.
fn digits(text: &str) -> Option<(u64, &str)> {
    let end = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((text[..end].parse().ok()?, &text[end..]))
}

/// `is_at_least_version`: both parse and `version` is not below `floor`.
fn is_at_least(version: &str, floor: &str) -> bool {
    matches!(
        (parse_version(version), parse_version(floor)),
        (Some(version), Some(floor)) if version >= floor
    )
}
