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
