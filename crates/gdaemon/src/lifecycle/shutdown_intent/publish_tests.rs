use super::*;
use std::process::Command;

const ACTIVE: &str = "shutdown_intent_active.json";
const SOURCE: &str = "shutdown_source.json";

/// Python's own reader, through the synced repository venv, without consuming the marker.
const PYTHON_READ: &str = r#"
import json, sys
from pathlib import Path
from gobby.shutdown_intent import read_shutdown_intent
record = read_shutdown_intent(home=Path(sys.argv[1]), consume=False, max_age_seconds=60.0)
print(json.dumps({
    "intent": record.intent.value,
    "source": record.source,
    "sender_pid": record.sender_pid,
    "stale": record.stale,
    "error": record.error,
    "drain_terminals": record.drain_terminals,
}))
"#;

fn python_reads(home: &Path) -> Value {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(repo.join(".venv/bin/python"))
        .args(["-c", PYTHON_READ])
        .arg(home)
        .current_dir(&repo)
        .output()
        .expect("the repository venv's python runs");
    assert!(
        output.status.success(),
        "Python's reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("the reader prints one JSON object")
}

fn names(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(home)
        .expect("the home lists")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn terminals() -> serde_json::Map<String, Value> {
    let mut details = serde_json::Map::new();
    details.insert("drain_terminals".into(), Value::Bool(true));
    details
}

#[test]
fn open_slot_publishes_both_files_that_python_reads() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 7);
    let published = publish_intent(
        home.path(),
        &slot,
        7,
        "http_restart",
        MarkerIntent::Restart,
        Some(terminals()),
    )?;
    assert_eq!(published, Published::Renamed);
    assert_eq!(names(home.path()), [ACTIVE, SOURCE], "no temp file remains");
    let active = std::fs::read(home.path().join(ACTIVE))?;
    assert_eq!(
        active,
        std::fs::read(home.path().join(SOURCE))?,
        "both files hold one record"
    );
    let record: Value = serde_json::from_slice(&active)?;
    assert_eq!(record["source"], "http_restart");
    assert_eq!(record["intent"], "restart");
    assert_eq!(record["sender_pid"], std::process::id());
    assert!(
        record["timestamp"].is_f64(),
        "the timestamp is UNIX seconds"
    );
    assert_eq!(record["details"]["drain_terminals"], true);
    assert!(record["details"]["sender_argv"].is_array());
    assert!(record["details"]["sender_cwd"].is_string());
    assert!(record["details"]["sender_ppid"].is_u64());
    let python = python_reads(home.path());
    assert_eq!(python["intent"], "restart", "{python}");
    assert_eq!(python["source"], "http_restart", "{python}");
    assert_eq!(python["stale"], false, "{python}");
    assert_eq!(python["error"], Value::Null, "{python}");
    assert_eq!(python["drain_terminals"], true, "{python}");
    Ok(())
}

#[test]
fn stop_marker_without_details_reads_as_a_stop_without_drain() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 1);
    let published = publish_intent(
        home.path(),
        &slot,
        1,
        "lease_handoff",
        MarkerIntent::Stop,
        None,
    )?;
    assert_eq!(published, Published::Renamed);
    let python = python_reads(home.path());
    assert_eq!(python["intent"], "stop", "{python}");
    assert_eq!(python["source"], "lease_handoff", "{python}");
    assert_eq!(python["drain_terminals"], false, "{python}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn published_files_are_owner_only() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 1);
    publish_intent(
        home.path(),
        &slot,
        1,
        "http_shutdown",
        MarkerIntent::Stop,
        None,
    )?;
    for name in [ACTIVE, SOURCE] {
        let mode = std::fs::metadata(home.path().join(name))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name} is owner-only");
    }
    Ok(())
}

#[test]
fn closed_slot_removes_its_temps_and_publishes_nothing() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let cli = br#"{"source":"cli","intent":"restart","timestamp":1.0}"#;
    std::fs::write(home.path().join(ACTIVE), cli)?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 3);
    assert_eq!(
        slot.state(),
        SlotState::Open(3),
        "the slot opened for this stop"
    );
    close_slot(&slot, 3);
    assert_eq!(slot.state(), SlotState::Closed);
    let published = publish_intent(
        home.path(),
        &slot,
        3,
        "http_shutdown",
        MarkerIntent::Stop,
        None,
    )?;
    assert_eq!(published, Published::SlotClosed);
    assert_eq!(
        names(home.path()),
        [ACTIVE],
        "no temp file and no source file remain"
    );
    assert_eq!(
        std::fs::read(home.path().join(ACTIVE))?,
        cli,
        "the CLI marker is untouched"
    );
    Ok(())
}

#[test]
fn slot_open_for_another_stop_publishes_nothing() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 2);
    assert_eq!(slot.state(), SlotState::Open(2));
    let published = publish_intent(
        home.path(),
        &slot,
        1,
        "http_restart",
        MarkerIntent::Restart,
        None,
    )?;
    assert_eq!(
        published,
        Published::SlotClosed,
        "a stale stop's writer publishes nothing"
    );
    assert!(names(home.path()).is_empty(), "nothing is left behind");
    Ok(())
}

#[test]
fn stale_close_leaves_the_successors_slot_open() -> io::Result<()> {
    // A stop's closer that missed its bound runs after a respawn, once the next stop opened.
    let home = tempfile::tempdir()?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 1);
    open_slot(&slot, 2);
    close_slot(&slot, 1);
    assert_eq!(
        slot.state(),
        SlotState::Open(2),
        "the stale close leaves the successor's slot open"
    );
    let published = publish_intent(
        home.path(),
        &slot,
        2,
        "http_restart",
        MarkerIntent::Restart,
        None,
    )?;
    assert_eq!(
        published,
        Published::Renamed,
        "the successor's writer still publishes"
    );
    close_slot(&slot, 2);
    assert_eq!(slot.state(), SlotState::Closed, "its own close closes it");
    Ok(())
}

#[test]
fn publish_replaces_an_existing_marker() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join(ACTIVE),
        br#"{"source":"cli","intent":"restart","timestamp":1.0}"#,
    )?;
    let slot = MarkerSlot::new();
    open_slot(&slot, 1);
    publish_intent(
        home.path(),
        &slot,
        1,
        "http_shutdown",
        MarkerIntent::Stop,
        None,
    )?;
    let python = python_reads(home.path());
    assert_eq!(python["intent"], "stop", "the last writer wins: {python}");
    assert_eq!(python["source"], "http_shutdown", "{python}");
    Ok(())
}

/// The W1 marker writer flushes with plain fsync, as Python's `os.fsync` does
/// (src/gobby/shutdown_intent.py:177, :214). std's `sync_all` is a full drive-cache flush
/// (`F_FULLFSYNC`) on macOS, and a writer on it pays three inside `MARKER_IO`. The window
/// runs from the staged-file writer through `publish_intent`'s directory sync.
#[test]
fn marker_writer_flushes_with_plain_fsync() {
    let source = include_str!("../shutdown_intent.rs");
    let start = source
        .find("struct Staged(")
        .expect("the window's start anchor `struct Staged(` is in shutdown_intent.rs");
    let end = source
        .find("#[path = \"shutdown_intent/publish_tests.rs\"]")
        .expect("the window's end anchor, the publish_tests module path, is in shutdown_intent.rs");
    assert!(
        start < end,
        "the staged-file writer comes before the test module"
    );
    let writer = &source[start..end];
    assert!(
        writer.contains("pub fn publish_intent("),
        "the window covers publish_intent"
    );
    assert!(
        !writer.contains("sync_all"),
        "the W1 marker writer calls std sync_all (F_FULLFSYNC on macOS)"
    );
    assert_eq!(
        writer.matches("rustix::fs::fsync(").count(),
        2,
        "one plain fsync in the staged-file writer and one on the home directory"
    );
}

/// A home the directory sync cannot open still publishes, because both markers are already
/// renamed into place: Python's `_fsync_parent_directory` skips the sync on EACCES
/// (src/gobby/shutdown_intent.py:194-218).
#[cfg(unix)]
#[test]
fn home_the_sync_cannot_open_still_publishes() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    /// Gives the home back its owner's read bit, so the temp dir is removed even after a panic.
    struct Readable<'a>(&'a Path);
    impl Drop for Readable<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    assert!(
        !nix::unistd::geteuid().is_root(),
        "requires non-root: root opens a 0o300 directory, so the row would pass vacuously"
    );
    let home = tempfile::tempdir()?;
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o300))?;
    let readable = Readable(home.path());
    let slot = MarkerSlot::new();
    open_slot(&slot, 1);
    let published = publish_intent(
        home.path(),
        &slot,
        1,
        "http_shutdown",
        MarkerIntent::Stop,
        None,
    )
    .expect("a home the sync cannot open (EACCES) still publishes, as Python's writer does");
    drop(readable);
    assert_eq!(published, Published::Renamed);
    assert_eq!(
        names(home.path()),
        [ACTIVE, SOURCE],
        "both markers are visible and no temp file remains"
    );
    Ok(())
}

/// The home's flush skips exactly Python's unsupported errnos
/// (src/gobby/shutdown_intent.py:198-204) and propagates any other.
#[cfg(unix)]
#[test]
fn home_flush_skips_exactly_pythons_unsupported_errnos() {
    use rustix::io::Errno;
    for errno in [
        Errno::ACCESS,
        Errno::BADF,
        Errno::INVAL,
        Errno::NOTSUP,
        Errno::PERM,
    ] {
        assert!(
            dir_sync_unsupported(&io::Error::from(errno)),
            "{errno:?} skips the home's flush, as in Python"
        );
    }
    for errno in [Errno::IO, Errno::NOSPC] {
        assert!(
            !dir_sync_unsupported(&io::Error::from(errno)),
            "{errno:?} propagates"
        );
    }
}
