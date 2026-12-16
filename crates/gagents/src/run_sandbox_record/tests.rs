use std::path::Path;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::sandbox_list_record;

/// Writes an active run's live log and returns its path.
fn live_log(home: &TempDir, run: &str, contents: &[u8]) -> String {
    let path = home.path().join(format!(
        "runtime/managed-executions/{run}/logs/violations.jsonl"
    ));
    std::fs::create_dir_all(path.parent().expect("log directory")).expect("create log directory");
    std::fs::write(&path, contents).expect("write log");
    path.to_string_lossy().into_owned()
}

/// The listed count and truncation flag of an active run whose sandbox stores `fields`.
fn counted(home: &Path, fields: Value, budget: &mut u64) -> (Value, Option<Value>) {
    let record = sandbox_list_record(Some(&fields), true, home, budget);
    (
        record["violation_count"].clone(),
        record.get("violation_count_truncated").cloned(),
    )
}

#[test]
fn a_listing_stops_reading_logs_at_its_budget_and_flags_the_counts_it_cut() {
    let home = tempfile::tempdir().expect("home");
    let whole = live_log(&home, "whole", b"a\nb\nc\n");
    let cut = live_log(&home, "cut", b"a\nb\nc\n");
    let spent = live_log(&home, "spent", b"a\n");
    let mut budget = 10;
    // Six bytes leave four.
    assert_eq!(
        counted(home.path(), json!({"violation_path": whole}), &mut budget),
        (json!(3), None)
    );
    assert_eq!(budget, 4);
    // Four bytes reach the end of the second line; the third is never read.
    assert_eq!(
        counted(home.path(), json!({"violation_path": cut}), &mut budget),
        (json!(2), Some(json!(true)))
    );
    assert_eq!(budget, 0);
    // A spent budget reads nothing and says so.
    assert_eq!(
        counted(home.path(), json!({"violation_path": spent}), &mut budget),
        (json!(0), Some(json!(true)))
    );
    // One long line is scanned only as far as the budget allows.
    let long = live_log(&home, "long", &vec![b'x'; 1 << 20]);
    let mut budget = 1_000;
    assert_eq!(
        counted(home.path(), json!({"violation_path": long}), &mut budget),
        (json!(1), Some(json!(true)))
    );
    assert_eq!(budget, 0);
}

#[test]
fn a_log_the_held_open_refuses_falls_back_to_the_frozen_count() {
    let home = tempfile::tempdir().expect("home");
    // A named pipe at a trusted log path: never opened, so the listing never blocks on it.
    let pipe = live_log(&home, "pipe", b"");
    std::fs::remove_file(&pipe).expect("clear the log path");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo {pipe}");
    // A regular file with a second link passes the path check; the held open refuses it.
    let linked = live_log(&home, "linked", b"a\nb\n");
    std::fs::hard_link(&linked, home.path().join("second-link")).expect("link the log");
    for path in [pipe, linked] {
        let mut budget = 1_000;
        assert_eq!(
            counted(
                home.path(),
                json!({"violation_path": path, "violation_count": 5}),
                &mut budget
            ),
            (json!(5), None),
            "{path}"
        );
        assert_eq!(budget, 1_000, "{path}");
    }
}
