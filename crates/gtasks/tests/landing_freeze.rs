//! The landing freeze file, against the state Python's `tasks/landing_policy.py` stores and
//! reads: the golden vector `tests/contracts/v3/landing_freeze_vector.json`, and further rows
//! whose expected values were taken from `read_freeze` and `write_freeze`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_tasks::landing_freeze::{
    FreezeRequest, LandingFreeze, UNREADABLE_FREEZE_REASON, freeze_path, read_freeze, write_freeze,
};
use serde_json::{Value, json};

const SESSION: &str = "5d0c7f7e-3c39-4f0e-9a51-0b6f3d1f2a10";

/// A git common directory that is removed on drop.
struct CommonDir(PathBuf);

impl CommonDir {
    fn new() -> Result<Self> {
        let root =
            std::env::temp_dir().join(format!("gobby-landing-freeze-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    /// A common directory whose freeze file holds `bytes`.
    fn with_file(bytes: &[u8]) -> Result<Self> {
        let dir = Self::new()?;
        fs::create_dir(dir.folder())?;
        fs::write(dir.file(), bytes)?;
        Ok(dir)
    }

    fn folder(&self) -> PathBuf {
        self.0.join("gobby")
    }

    fn file(&self) -> PathBuf {
        self.folder().join("landing-freeze.json")
    }

    /// The names in the `gobby` folder, sorted.
    fn names(&self) -> Result<Vec<String>> {
        let mut names = fs::read_dir(self.folder())?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }
}

impl Drop for CommonDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn vector() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/landing_freeze_vector.json"
    ))?)
}

fn rows<'a>(vector: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    let rows = vector[key].as_array().with_context(|| key.to_owned())?;
    anyhow::ensure!(!rows.is_empty(), "the vector has no {key} rows");
    Ok(rows)
}

fn state(freeze: &LandingFreeze) -> Value {
    json!({
        "on": freeze.on,
        "reason": freeze.reason,
        "set_by_session_id": freeze.set_by_session_id,
        "set_at": freeze.set_at,
        "task_id": freeze.task_id,
    })
}

fn unreadable() -> Value {
    json!({
        "on": true,
        "reason": UNREADABLE_FREEZE_REASON,
        "set_by_session_id": null,
        "set_at": null,
        "task_id": null,
    })
}

fn off(reason: &str) -> Value {
    json!({
        "on": false,
        "reason": reason,
        "set_by_session_id": null,
        "set_at": null,
        "task_id": null,
    })
}

fn request(reason: &str) -> FreezeRequest<'_> {
    FreezeRequest {
        on: true,
        reason,
        session_id: SESSION,
        task_id: None,
    }
}

#[test]
fn freeze_path_is_the_recorded_path() -> Result<()> {
    let vector = vector()?;
    let recorded = vector["path"].as_str().context("path")?;
    assert_eq!(
        freeze_path(Path::new("/repo/.git")),
        Path::new("/repo/.git").join(recorded)
    );
    Ok(())
}

#[test]
fn writes_match_the_recorded_file_and_read_back() -> Result<()> {
    let vector = vector()?;
    for row in rows(&vector, "writes")? {
        let arguments = &row["arguments"];
        let dir = CommonDir::new()?;

        let before = DateTime::<Utc>::from(SystemTime::now()).timestamp_micros();
        let written = write_freeze(
            &dir.0,
            FreezeRequest {
                on: arguments["on"].as_bool().context("on")?,
                reason: arguments["reason"].as_str().context("reason")?,
                session_id: SESSION,
                task_id: arguments["task_id"].as_str(),
            },
        )?;
        let after = DateTime::<Utc>::from(SystemTime::now()).timestamp_micros();

        let set_at = written.set_at.clone().context("set_at")?;
        assert!(set_at.ends_with("+00:00"), "{set_at}");
        let stamped = DateTime::parse_from_rfc3339(&set_at)?;
        // Python's `isoformat()`: six fractional digits, or none when they are all zero.
        let precision = match stamped.timestamp_subsec_micros() {
            0 => SecondsFormat::Secs,
            _ => SecondsFormat::Micros,
        };
        assert_eq!(set_at, stamped.to_rfc3339_opts(precision, false));
        assert!(
            (before..=after).contains(&stamped.timestamp_micros()),
            "{set_at}"
        );

        let recorded = |key: &str| -> Result<Value> {
            let mut value = row[key].clone();
            assert_eq!(value["set_by_session_id"], "@uuid:1@");
            assert_eq!(value["set_at"], "@ts:1@");
            value["set_by_session_id"] = json!(SESSION);
            value["set_at"] = json!(set_at);
            Ok(value)
        };
        let text = serde_json::to_string_pretty(&recorded("file")?)? + "\n";
        assert_eq!(fs::read_to_string(dir.file())?, text);
        assert_eq!(state(&written), recorded("read")?);
        assert_eq!(read_freeze(&dir.0), written);
        assert_eq!(dir.names()?, ["landing-freeze.json"]);
    }
    Ok(())
}

#[test]
fn reads_match_the_recorded_states() -> Result<()> {
    let vector = vector()?;
    for row in rows(&vector, "reads")? {
        let dir = match row["text"].as_str() {
            Some(text) => CommonDir::with_file(text.as_bytes())?,
            None => CommonDir::new()?,
        };
        assert_eq!(state(&read_freeze(&dir.0)), row["read"], "{}", row["label"]);
    }
    Ok(())
}

#[test]
fn reads_of_other_text_match_python() -> Result<()> {
    let rows: [(&str, &[u8], Value); 12] = [
        ("empty", b"", unreadable()),
        (
            "text after the object",
            br#"{"on": false, "reason": "x"} x"#,
            unreadable(),
        ),
        (
            "byte order mark",
            b"\xef\xbb\xbf{\"on\": false, \"reason\": \"x\"}",
            unreadable(),
        ),
        (
            "invalid UTF-8",
            b"{\"on\": false, \"reason\": \"\xff\"}",
            unreadable(),
        ),
        ("no on", br#"{"reason": "x"}"#, unreadable()),
        ("no reason", br#"{"on": false}"#, unreadable()),
        ("null on", br#"{"on": null, "reason": "x"}"#, unreadable()),
        ("number on", br#"{"on": 0, "reason": "x"}"#, unreadable()),
        (
            "null reason",
            br#"{"on": false, "reason": null}"#,
            unreadable(),
        ),
        (
            "only the required keys",
            br#"{"on": false, "reason": "x"}"#,
            off("x"),
        ),
        (
            "another key",
            br#"{"on": false, "reason": "x", "z": [1]}"#,
            off("x"),
        ),
        (
            "a repeated key",
            br#"{"on": true, "on": false, "reason": "x"}"#,
            off("x"),
        ),
    ];
    for (label, bytes, expected) in rows {
        let dir = CommonDir::with_file(bytes)?;
        assert_eq!(state(&read_freeze(&dir.0)), expected, "{label}");
    }
    Ok(())
}

/// Text the native decoder refuses leaves landings frozen where Python reads the stored state
/// or, for the 5,000-digit integer and the million nested arrays, raises (COORD-26970-N1).
#[test]
fn text_beyond_the_native_decoder_reads_as_frozen() -> Result<()> {
    let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
    for (label, value) in [
        ("NaN", "NaN".to_owned()),
        ("a number beyond the float range", "1e999".to_owned()),
        ("a 5,000-digit integer", "9".repeat(5000)),
        ("200 nested arrays", nested(200)),
        ("a million nested arrays", nested(1_000_000)),
    ] {
        let text = format!(r#"{{"on": false, "reason": "x", "z": {value}}}"#);
        let dir = CommonDir::with_file(text.as_bytes())?;
        assert_eq!(state(&read_freeze(&dir.0)), unreadable(), "{label}");
    }
    Ok(())
}

/// Python stores and reads back a reason holding a lone surrogate, which Rust text cannot hold.
/// It reads as U+FFFD, so a bound freeze keeps its task.
#[test]
fn a_lone_surrogate_in_the_reason_keeps_the_bound_task() -> Result<()> {
    for (stored, reason) in [
        (r"a \ud800 b", "a \u{fffd} b"),
        (r"\udc00", "\u{fffd}"),
        (r"\ud800\u0041", "\u{fffd}A"),
        (r"\ud800\ud83d\ude00", "\u{fffd}\u{1f600}"),
        (r"\\ud800 \ud800", "\\ud800 \u{fffd}"),
    ] {
        let text = format!(
            r#"{{"on": true, "reason": "{stored}", "set_by_session_id": "s", "set_at": "t", "task_id": "bound"}}"#
        );
        let dir = CommonDir::with_file(text.as_bytes())?;
        assert_eq!(
            state(&read_freeze(&dir.0)),
            json!({
                "on": true,
                "reason": reason,
                "set_by_session_id": "s",
                "set_at": "t",
                "task_id": "bound",
            }),
            "{stored}"
        );
    }
    Ok(())
}

#[test]
fn a_path_that_is_not_a_readable_file_reads_as_frozen() -> Result<()> {
    let folder = CommonDir::new()?;
    fs::create_dir_all(folder.file())?;
    assert_eq!(state(&read_freeze(&folder.0)), unreadable(), "a folder");

    let parent = CommonDir::new()?;
    fs::write(parent.folder(), "x")?;
    assert_eq!(
        state(&read_freeze(&parent.0)),
        unreadable(),
        "a file where the gobby folder belongs"
    );
    Ok(())
}

#[test]
fn a_reason_is_stored_escaped_as_python_stores_it() -> Result<()> {
    let reason = "caf\u{e9} \"q\" \\ \n\t\u{1}\u{7f} \u{1f600} / <>";
    let dir = CommonDir::new()?;
    let written = write_freeze(&dir.0, request(reason))?;

    let stored = fs::read_to_string(dir.file())?;
    assert_eq!(
        stored.lines().nth(2),
        Some(r#"  "reason": "caf\u00e9 \"q\" \\ \n\t\u0001\u007f \ud83d\ude00 / <>","#)
    );
    assert_eq!(read_freeze(&dir.0), written);
    assert_eq!(written.reason, reason);
    Ok(())
}

#[test]
fn a_write_replaces_the_stored_freeze() -> Result<()> {
    let dir = CommonDir::with_file(b"{")?;
    write_freeze(&dir.0, request("first"))?;
    let second = write_freeze(
        &dir.0,
        FreezeRequest {
            on: false,
            ..request("second")
        },
    )?;
    assert_eq!(second.reason, "second");
    assert_eq!(read_freeze(&dir.0), second);
    assert_eq!(dir.names()?, ["landing-freeze.json"]);
    Ok(())
}

#[test]
fn a_write_that_cannot_replace_the_path_leaves_no_temp_file() -> Result<()> {
    let dir = CommonDir::new()?;
    fs::create_dir_all(dir.file().join("kept"))?;
    let error = write_freeze(&dir.0, request("blocked")).expect_err("a folder is in the way");
    assert_ne!(error.kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(dir.names()?, ["landing-freeze.json"]);
    assert!(dir.file().join("kept").is_dir());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_failed_write_keeps_the_stored_freeze() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = CommonDir::with_file(br#"{"on": false, "reason": "kept"}"#)?;
    fs::set_permissions(dir.folder(), fs::Permissions::from_mode(0o500))?;
    let outcome = write_freeze(&dir.0, request("refused"));
    fs::set_permissions(dir.folder(), fs::Permissions::from_mode(0o700))?;

    let error = outcome.expect_err("the folder is read-only");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(state(&read_freeze(&dir.0)), off("kept"));
    assert_eq!(dir.names()?, ["landing-freeze.json"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_link_at_the_path_is_followed_by_a_read_and_replaced_by_a_write() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = CommonDir::new()?;
    let target = dir.0.join("target.json");
    fs::create_dir(dir.folder())?;
    symlink(&target, dir.file())?;
    assert_eq!(state(&read_freeze(&dir.0)), off(""), "a dangling link");

    let text = r#"{"on": false, "reason": "linked"}"#;
    fs::write(&target, text)?;
    assert_eq!(state(&read_freeze(&dir.0)), off("linked"));

    let written = write_freeze(&dir.0, request("stored"))?;
    let stored = fs::symlink_metadata(dir.file())?;
    assert!(stored.is_file());
    assert_eq!(stored.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&target)?, text);
    assert_eq!(read_freeze(&dir.0), written);
    Ok(())
}

/// Neither a freeze nor a thaw needs an unreadable file repaired by hand first.
#[test]
fn a_write_recovers_an_unreadable_file() -> Result<()> {
    for on in [true, false] {
        let dir = CommonDir::with_file(b"{")?;
        assert_eq!(state(&read_freeze(&dir.0)), unreadable());
        let written = write_freeze(
            &dir.0,
            FreezeRequest {
                on,
                ..request("recovered")
            },
        )?;
        assert_eq!(written.on, on);
        assert_eq!(read_freeze(&dir.0), written);
    }
    Ok(())
}
