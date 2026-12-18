//! The ghook runtime stamp diagnostic that the status and health bodies report, the port
//! of `read_ghook_runtime_diagnostic` (`src/gobby/hooks/runtime_compat.py:92-194`).
//!
//! Named differences at the edges: a version component must fit `u64` and be ASCII digits
//! (Python's `\d+` takes any Unicode digit and any size), surrounding whitespace is
//! Unicode `White_Space` (Python's `str.strip` also strips `\x1c`-`\x1f`), and an integer
//! `schema_version` beyond `u64` reads as malformed.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use serde_json::{Map, Number, Value, json};

/// `SUPPORTED_HOOK_ENVELOPE_SCHEMA_VERSION`.
const SUPPORTED_SCHEMA_VERSION: u64 = 1;
const NOT_JSON: &str = "Runtime stamp is not valid UTF-8 JSON.";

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
    let stamp_path = home.join("bin").join(".ghook-runtime.json");
    let diagnostic = |state: State, detail: String| HookRuntime {
        state,
        stamp_path: stamp_path.clone(),
        detail,
        schema_version: None,
        ghook_version: None,
        response_capability: None,
    };
    let bytes = match std::fs::read(&stamp_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return diagnostic(
                State::Absent,
                "Runtime stamp is absent; compatibility has not been observed.".into(),
            );
        }
        Err(error) => {
            return diagnostic(
                State::Malformed,
                format!(
                    "Runtime stamp could not be read ({}).",
                    python_os_error(error.kind())
                ),
            );
        }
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
