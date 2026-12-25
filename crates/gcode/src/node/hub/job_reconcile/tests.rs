use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;

const RUN: &str = "run-7";
const PROJECT: &str = "0d6f3b8e-4c1a-4e55-9a07-5f1d2c3b4a10";

type Log = Rc<RefCell<Vec<String>>>;

/// A scripted gateway: each step pops its next answer and logs the call.
#[derive(Default)]
struct Script {
    log: Log,
    dry_runs: VecDeque<Result<Value, String>>,
    indexes: VecDeque<Result<(), String>>,
    rebuilds: VecDeque<Result<(), String>>,
    applies: VecDeque<Result<Value, String>>,
    apply_calls: Vec<(String, PathBuf)>,
}

impl ReconcileGateway for Script {
    fn dry_run(&mut self) -> Result<Value, String> {
        self.log.borrow_mut().push("dry_run".into());
        self.dry_runs.pop_front().expect("scripted dry run")
    }

    fn full_index(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("full_index".into());
        self.indexes.pop_front().expect("scripted index")
    }

    fn rebuild(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("rebuild".into());
        self.rebuilds.pop_front().expect("scripted rebuild")
    }

    fn apply(&mut self, expect_digest: &str, receipt_path: &Path) -> Result<Value, String> {
        self.log.borrow_mut().push("apply".into());
        self.apply_calls
            .push((expect_digest.to_owned(), receipt_path.to_path_buf()));
        self.applies.pop_front().expect("scripted apply")
    }
}

/// The dry-run report shape `json_report` prints, with every class populated.
fn report(digest: &str, points: u64, symbols: u64) -> Value {
    json!({
        "project_id": PROJECT,
        "collection": "code_symbols_fixture",
        "mode": "dry_run",
        "success": true,
        "points_scanned": points,
        "pg_symbols": symbols,
        "orphans": {
            "stale_symbol": {"count": 2, "ids": ["a", "b"]},
            "foreign_project": {"count": 0, "ids": []},
        },
        "missing": {
            "synced_missing_current": {"versions": 1, "symbols": 4, "version_ids": ["v1"]},
        },
        "inventory_digest": digest,
    })
}

#[cfg(unix)]
fn complete_apply() -> Value {
    json!({"mode": "apply", "success": true, "complete": true})
}

fn run(script: &mut Script, apply_enabled: bool, receipt_dir: &Path) -> NightlyReconcileReceipt {
    let log = Rc::clone(&script.log);
    run_attempts(
        script,
        RUN,
        PROJECT,
        apply_enabled,
        receipt_dir,
        &mut || {
            log.borrow_mut().push("step".into());
            Ok(())
        },
    )
}

fn calls(script: &Script) -> Vec<String> {
    script
        .log
        .borrow()
        .iter()
        .filter(|call| call.as_str() != "step")
        .cloned()
        .collect()
}

fn private_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("receipt parent")
}

#[test]
fn a_dry_run_records_its_digest_and_class_counts() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(report("sha256:d1", 9, 12)));

    let receipt = run(&mut script, false, &dir.path().join("receipts"));

    assert_eq!(calls(&script), ["dry_run"]);
    assert_eq!(receipt.run_id, RUN);
    assert_eq!(receipt.project_id, PROJECT);
    assert_eq!(receipt.mode, MODE_DRY_RUN);
    assert_eq!(receipt.outcome, OUTCOME_COMPLETED);
    assert_eq!(receipt.retries, 0);
    assert_eq!(receipt.error, None);
    assert_eq!(receipt.digest.as_deref(), Some("sha256:d1"));
    // An orphan class collapses to its count; a missing class drops its id list.
    assert_eq!(
        receipt.class_counts,
        json!({
            "points_scanned": 9,
            "pg_symbols": 12,
            "orphans": {"stale_symbol": 2, "foreign_project": 0},
            "missing": {"synced_missing_current": {"versions": 1, "symbols": 4}},
        })
    );
    assert!(
        !dir.path().join("receipts").exists(),
        "a dry run writes no receipt file"
    );
}

#[test]
fn class_counts_keep_odd_entries_and_drop_non_object_classes() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(json!({
        "success": true,
        "points_scanned": 1,
        "pg_symbols": 1,
        "orphans": {"odd": 5, "listed": {"ids": ["x"], "note": "kept"}},
        "missing": ["not", "an", "object"],
        "inventory_digest": "sha256:odd",
    })));

    let receipt = run(&mut script, false, dir.path());

    assert_eq!(
        receipt.class_counts,
        json!({
            "points_scanned": 1,
            "pg_symbols": 1,
            "orphans": {"odd": 5, "listed": {"note": "kept"}},
            "missing": {},
        })
    );
}

#[test]
fn a_failed_attempt_retries_from_a_fresh_dry_run() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Err("qdrant down".into()));
    script.dry_runs.push_back(Err("qdrant down".into()));
    script.dry_runs.push_back(Ok(report("sha256:d3", 3, 3)));

    let receipt = run(&mut script, false, dir.path());

    assert_eq!(calls(&script), ["dry_run", "dry_run", "dry_run"]);
    assert_eq!(receipt.outcome, OUTCOME_COMPLETED);
    assert_eq!(receipt.retries, 2);
    assert_eq!(receipt.error, None);
    assert_eq!(receipt.digest.as_deref(), Some("sha256:d3"));
}

#[test]
fn three_failed_attempts_record_the_last_error_and_no_observation() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Err("first".into()));
    script.dry_runs.push_back(Err("second".into()));
    script.dry_runs.push_back(Err("third".into()));

    let receipt = run(&mut script, false, dir.path());

    assert_eq!(calls(&script).len(), MAX_ATTEMPTS as usize);
    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(receipt.retries, 2);
    assert_eq!(receipt.error.as_deref(), Some("dry run: third"));
    assert_eq!(receipt.digest, None);
    assert_eq!(receipt.class_counts, json!({}));
}

#[test]
fn a_report_without_counts_fails_the_attempt() {
    let dir = private_dir();
    let mut script = Script::default();
    for _ in 0..MAX_ATTEMPTS {
        script
            .dry_runs
            .push_back(Ok(json!({"success": true, "inventory_digest": "sha256:x"})));
    }

    let receipt = run(&mut script, false, dir.path());

    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(
        receipt.error.as_deref(),
        Some("dry run: output is missing the inventory counts")
    );
}

#[test]
fn a_report_without_success_fails_the_attempt() {
    let dir = private_dir();
    let mut script = Script::default();
    for _ in 0..MAX_ATTEMPTS {
        let mut payload = report("sha256:x", 1, 1);
        payload["success"] = json!(false);
        script.dry_runs.push_back(Ok(payload));
    }

    let receipt = run(&mut script, false, dir.path());

    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(
        receipt.error.as_deref(),
        Some("dry run: gcode did not report success")
    );
}

// Apply is refused on non-Unix before any step, so apply-mode expectations are Unix-only.
#[cfg(unix)]
#[test]
fn apply_uses_the_observed_digest_and_one_receipt_per_attempt() {
    let dir = private_dir();
    let receipt_dir = dir.path().join("nightly");
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(report("sha256:a1", 4, 4)));
    script.dry_runs.push_back(Ok(report("sha256:a2", 4, 4)));
    script.applies.push_back(Err("inventory changed".into()));
    script.applies.push_back(Ok(complete_apply()));

    let receipt = run(&mut script, true, &receipt_dir);

    assert_eq!(calls(&script), ["dry_run", "apply", "dry_run", "apply"]);
    assert_eq!(
        script.apply_calls,
        [
            (
                "sha256:a1".to_owned(),
                receipt_dir.join(format!("{RUN}-{PROJECT}-attempt-1.json"))
            ),
            (
                "sha256:a2".to_owned(),
                receipt_dir.join(format!("{RUN}-{PROJECT}-attempt-2.json"))
            ),
        ]
    );
    assert_eq!(receipt.mode, MODE_APPLY);
    assert_eq!(receipt.outcome, OUTCOME_COMPLETED);
    assert_eq!(receipt.retries, 1);
    assert_eq!(receipt.digest.as_deref(), Some("sha256:a2"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&receipt_dir)
            .expect("receipt directory created")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[cfg(unix)]
#[test]
fn an_incomplete_apply_fails_the_attempt_and_keeps_the_last_observation() {
    let dir = private_dir();
    let mut script = Script::default();
    for n in 1..=MAX_ATTEMPTS {
        script
            .dry_runs
            .push_back(Ok(report(&format!("sha256:i{n}"), 2, 2)));
        script
            .applies
            .push_back(Ok(json!({"success": true, "complete": false})));
    }

    let receipt = run(&mut script, true, dir.path());

    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(receipt.retries, 2);
    assert_eq!(
        receipt.error.as_deref(),
        Some("apply: gcode did not report a complete apply")
    );
    assert_eq!(receipt.digest.as_deref(), Some("sha256:i3"));
    assert_eq!(receipt.class_counts["points_scanned"], json!(2));
}

#[cfg(unix)]
#[test]
fn apply_repairs_empty_symbols_then_empty_points_before_applying() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(report("sha256:e0", 0, 0)));
    script.dry_runs.push_back(Ok(report("sha256:e1", 0, 7)));
    script.dry_runs.push_back(Ok(report("sha256:e2", 7, 7)));
    script.indexes.push_back(Ok(()));
    script.rebuilds.push_back(Ok(()));
    script.applies.push_back(Ok(complete_apply()));

    let receipt = run(&mut script, true, dir.path());

    assert_eq!(
        calls(&script),
        [
            "dry_run",
            "full_index",
            "dry_run",
            "rebuild",
            "dry_run",
            "apply"
        ]
    );
    assert_eq!(script.apply_calls[0].0, "sha256:e2");
    assert_eq!(receipt.outcome, OUTCOME_COMPLETED);
    assert_eq!(receipt.digest.as_deref(), Some("sha256:e2"));
}

#[cfg(unix)]
#[test]
fn an_input_still_empty_after_repair_is_never_applied() {
    let dir = private_dir();
    let mut script = Script::default();
    for _ in 0..MAX_ATTEMPTS {
        script.dry_runs.push_back(Ok(report("sha256:empty", 5, 0)));
        script.indexes.push_back(Ok(()));
        script.dry_runs.push_back(Ok(report("sha256:empty", 5, 0)));
    }

    let receipt = run(&mut script, true, dir.path());

    assert!(!calls(&script).iter().any(|call| call == "apply"));
    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(
        receipt.error.as_deref(),
        Some("input still empty after the repair; not applying")
    );
    // A discarded empty observation never reaches the receipt.
    assert_eq!(receipt.digest, None);
    assert_eq!(receipt.class_counts, json!({}));
}

#[cfg(unix)]
#[test]
fn a_failed_index_or_rebuild_fails_the_attempt_with_its_stage() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(report("sha256:s", 1, 0)));
    script.indexes.push_back(Err("index lock busy".into()));
    script.dry_runs.push_back(Ok(report("sha256:p", 0, 1)));
    script.rebuilds.push_back(Err("embedding offline".into()));
    script.dry_runs.push_back(Ok(report("sha256:p", 0, 1)));
    script.rebuilds.push_back(Err("embedding offline".into()));

    let receipt = run(&mut script, true, dir.path());

    assert_eq!(
        calls(&script),
        [
            "dry_run",
            "full_index",
            "dry_run",
            "rebuild",
            "dry_run",
            "rebuild"
        ]
    );
    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(
        receipt.error.as_deref(),
        Some("vector rebuild: embedding offline")
    );
}

#[cfg(unix)]
#[test]
fn the_step_hook_runs_before_every_step_and_its_error_fails_the_attempt() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(report("sha256:h0", 0, 0)));
    script.dry_runs.push_back(Ok(report("sha256:h1", 3, 3)));
    script.indexes.push_back(Ok(()));
    script.applies.push_back(Ok(complete_apply()));
    let log = Rc::clone(&script.log);
    let mut refusals = 1;

    let receipt = run_attempts(&mut script, RUN, PROJECT, true, dir.path(), &mut || {
        log.borrow_mut().push("step".into());
        if refusals > 0 {
            refusals -= 1;
            return Err("deadline passed".into());
        }
        Ok(())
    });

    assert_eq!(
        *script.log.borrow(),
        [
            "step",
            "step",
            "dry_run",
            "step",
            "full_index",
            "step",
            "dry_run",
            "step",
            "apply",
        ]
    );
    assert_eq!(receipt.outcome, OUTCOME_COMPLETED);
    assert_eq!(receipt.retries, 1);
}

#[test]
fn a_step_refusal_on_every_attempt_is_the_recorded_error() {
    let dir = private_dir();
    let mut script = Script::default();

    let receipt = run_attempts(&mut script, RUN, PROJECT, false, dir.path(), &mut || {
        Err("deadline passed".into())
    });

    assert!(calls(&script).is_empty());
    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(receipt.retries, 2);
    assert_eq!(receipt.error.as_deref(), Some("deadline passed"));
}

#[cfg(unix)]
#[test]
fn the_in_process_run_fails_every_dry_run_without_a_vector_store() {
    let dir = private_dir();
    let root = tempfile::tempdir().expect("fixture checkout");
    let ctx = crate::config::Context::for_machine(
        "postgresql://unused.invalid/none",
        "6b1f0a52-8d3e-4f7c-b2a9-0e4d5c6b7a81",
        PROJECT,
        root.path().to_path_buf(),
        crate::config::ProjectIndexScope::Single,
    );
    let mut steps = 0;

    let receipt = reconcile_project(&ctx, RUN, true, dir.path(), &mut || {
        steps += 1;
        Ok(())
    });

    assert_eq!(steps, MAX_ATTEMPTS);
    assert_eq!(receipt.project_id, PROJECT);
    assert_eq!(receipt.mode, MODE_APPLY);
    assert_eq!(receipt.outcome, OUTCOME_FAILED);
    assert_eq!(receipt.retries, 2);
    let error = receipt.error.expect("failure text");
    assert!(error.starts_with("dry run: ") && error.len() > "dry run: ".len());
}

#[test]
fn timestamps_are_utc_rfc3339_in_run_order() {
    let dir = private_dir();
    let mut script = Script::default();
    script.dry_runs.push_back(Ok(report("sha256:t", 1, 1)));

    let receipt = run(&mut script, false, dir.path());

    let started = chrono::DateTime::parse_from_rfc3339(&receipt.started_at).expect("started_at");
    let finished = chrono::DateTime::parse_from_rfc3339(&receipt.finished_at).expect("finished_at");
    assert!(receipt.started_at.ends_with("+00:00"));
    assert!(started <= finished);
}
