//! The landing freeze stored at `<git-common-dir>/gobby/landing-freeze.json`
//! (`tasks/landing_policy.py`).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::durable_file::durable_replace;
use crate::json::{Json, indent::dumps2};

/// A JSON escape to keep (group 1: a surrogate pair, or a backslash and one character) or a
/// lone surrogate escape.
static SURROGATE_ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)(\\u[dD][89abAB][[:xdigit:]]{2}\\u[dD][c-fC-F][[:xdigit:]]{2}|\\[^u])|\\u[dD][89a-fA-F][[:xdigit:]]{2}",
    )
    .expect("static surrogate escape pattern")
});

/// The reason reported for a freeze file that cannot be read or parsed.
pub const UNREADABLE_FREEZE_REASON: &str = "unreadable landing freeze file";

/// The stored landing freeze.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingFreeze {
    pub on: bool,
    pub reason: String,
    pub set_by_session_id: Option<String>,
    pub set_at: Option<String>,
    /// The task whose claim holder alone may change or clear the freeze, when bound.
    pub task_id: Option<String>,
}

/// A freeze to store: the new state, why, the session setting it and the task it is bound to.
#[derive(Debug, Clone, Copy)]
pub struct FreezeRequest<'a> {
    pub on: bool,
    pub reason: &'a str,
    pub session_id: &'a str,
    pub task_id: Option<&'a str>,
}

/// The freeze file of the repository that owns `git_common_dir`.
pub fn freeze_path(git_common_dir: &Path) -> PathBuf {
    git_common_dir.join("gobby").join("landing-freeze.json")
}

/// Reads the freeze. A missing file is off; an unreadable or malformed one is on.
pub fn read_freeze(git_common_dir: &Path) -> LandingFreeze {
    let unset = |on: bool, reason: &str| LandingFreeze {
        on,
        reason: reason.to_owned(),
        set_by_session_id: None,
        set_at: None,
        task_id: None,
    };
    match std::fs::read_to_string(freeze_path(git_common_dir)) {
        Ok(text) => parse(&text).unwrap_or_else(|| unset(true, UNREADABLE_FREEZE_REASON)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => unset(false, ""),
        Err(_) => unset(true, UNREADABLE_FREEZE_REASON),
    }
}

/// The freeze `text` holds, or `None` when it is not one. Unknown keys are ignored.
///
/// Python can store a reason holding a lone surrogate, which Rust text cannot hold. It reads as
/// U+FFFD, so the freeze keeps its bound task.
fn parse(text: &str) -> Option<LandingFreeze> {
    let text = SURROGATE_ESCAPE.replace_all(text, |escape: &Captures<'_>| {
        escape
            .get(1)
            .map_or(r"\ufffd", |kept| kept.as_str())
            .to_owned()
    });
    let fields: Map<String, Value> = serde_json::from_str(&text).ok()?;
    let optional = |key: &str| match fields.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    };
    Some(LandingFreeze {
        on: fields.get("on")?.as_bool()?,
        reason: fields.get("reason")?.as_str()?.to_owned(),
        set_by_session_id: optional("set_by_session_id")?,
        set_at: optional("set_at")?,
        task_id: optional("task_id")?,
    })
}

/// Stores the freeze, stamped with the current time, and returns it.
pub fn write_freeze(
    git_common_dir: &Path,
    request: FreezeRequest<'_>,
) -> io::Result<LandingFreeze> {
    let freeze = LandingFreeze {
        on: request.on,
        reason: request.reason.to_owned(),
        set_by_session_id: Some(request.session_id.to_owned()),
        set_at: Some(python_utc_timestamp(OffsetDateTime::now_utc())),
        task_id: request.task_id.map(str::to_owned),
    };
    let text = |value: &Option<String>| value.clone().map_or(Json::Null, Json::Str);
    let stored = Json::Object(vec![
        ("on".to_owned(), Json::Bool(freeze.on)),
        ("reason".to_owned(), Json::Str(freeze.reason.clone())),
        (
            "set_by_session_id".to_owned(),
            text(&freeze.set_by_session_id),
        ),
        ("set_at".to_owned(), text(&freeze.set_at)),
        ("task_id".to_owned(), text(&freeze.task_id)),
    ]);
    durable_replace(
        &freeze_path(git_common_dir),
        (dumps2(&stored) + "\n").as_bytes(),
        0o600,
    )?;
    Ok(freeze)
}

fn python_utc_timestamp(now: OffsetDateTime) -> String {
    let mut value = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let micros = now.microsecond();
    if micros != 0 {
        value.push_str(&format!(".{micros:06}"));
    }
    value.push_str("+00:00");
    value
}

#[cfg(test)]
mod tests {
    use super::{OffsetDateTime, python_utc_timestamp};
    use time::Duration;

    #[test]
    fn timestamp_omits_zero_micros_and_preserves_leading_zeros() {
        let whole = OffsetDateTime::UNIX_EPOCH;
        assert_eq!(python_utc_timestamp(whole), "1970-01-01T00:00:00+00:00");
        assert_eq!(
            python_utc_timestamp(whole + Duration::nanoseconds(1_234_567)),
            "1970-01-01T00:00:00.001234+00:00"
        );
    }
}
