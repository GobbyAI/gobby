//! The pending-record retry (Python `hooks_adapter._PENDING_RECORD_RETRIES` and
//! `_PENDING_RECORD_RETRY_DELAY_SECONDS`, hooks_adapter.py:79-80, loop :323-327). A pending
//! call's record can still be mid-write, or not yet flushed, when PreToolUse reads the
//! rollout. Only the three retryable states re-read: the rollout changed during the lookup,
//! an incomplete provider record, and no pending call matching the command. A workdir is
//! proven only from a complete record.

use std::time::{Duration, Instant};

use serde_json::json;

use super::*;

const RETRIES: &str = "codex_hook_observations.pending_record_retries";
const INTERVAL: &str = "codex_hook_observations.pending_record_retry_interval_ms";

fn limits(retries: u64, interval_ms: u64) -> CodexObservationLimits {
    CodexObservationLimits::from_values(&Map::from_iter([
        (RETRIES.to_owned(), json!(retries)),
        (INTERVAL.to_owned(), json!(interval_ms)),
    ]))
}

fn pending_call(call_id: &str, command: &str, workdir: &Path) -> String {
    json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command",
        "call_id":call_id,"arguments": json!({"cmd":command,"workdir":workdir}).to_string()}})
    .to_string()
}

struct Rollout {
    directory: tempfile::TempDir,
    path: PathBuf,
    workdir: PathBuf,
}

impl Rollout {
    fn new(initial: &str) -> std::io::Result<Self> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let workdir = directory.path().canonicalize()?;
        std::fs::write(&path, initial)?;
        Ok(Self {
            directory,
            path,
            workdir,
        })
    }

    fn observe(&self, limits: CodexObservationLimits, command: &str) -> Option<PendingShell> {
        let roots = TranscriptRoots {
            transcript_roots: &[self.directory.path().to_path_buf()],
            archive_dir: self.directory.path(),
        };
        let row = session(&self.path);
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots)
            .with_limits(limits)
            .pending_shell_call(&Map::new(), command)
    }

    /// Replace the rollout with `contents` after `delay`, as a provider flush does.
    fn flush_later(&self, delay: Duration, contents: String) -> std::thread::JoinHandle<()> {
        let path = self.path.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            std::fs::write(path, contents).expect("flush the rollout");
        })
    }

    fn proven(&self) -> Option<PendingShell> {
        Some(PendingShell::Proven {
            workdir: self.workdir.to_string_lossy().into_owned(),
            outer_call_id: None,
        })
    }
}

#[test]
fn a_record_completed_inside_the_retry_budget_is_proven() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let complete = format!(
        "{}\n",
        pending_call("pending-1", "printf late", &rollout.workdir)
    );
    std::fs::write(&rollout.path, &complete[..complete.len() / 2])?;
    let writer = rollout.flush_later(Duration::from_millis(100), complete);
    let observed = rollout.observe(limits(2, 200), "printf late");
    writer.join().expect("writer thread");
    assert_eq!(
        observed,
        rollout.proven(),
        "an incomplete record is retryable"
    );
    Ok(())
}

#[test]
fn a_record_written_inside_the_retry_budget_is_proven() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let other = pending_call("other-1", "printf other", &rollout.workdir);
    std::fs::write(&rollout.path, format!("{other}\n"))?;
    let late = pending_call("pending-1", "printf late", &rollout.workdir);
    let writer = rollout.flush_later(Duration::from_millis(100), format!("{other}\n{late}\n"));
    let observed = rollout.observe(limits(2, 200), "printf late");
    writer.join().expect("writer thread");
    assert_eq!(
        observed,
        rollout.proven(),
        "no matching pending call is retryable"
    );
    Ok(())
}

#[test]
fn an_exhausted_budget_stays_unproven_after_waiting_it_out() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let complete = format!(
        "{}\n",
        pending_call("pending-1", "printf never", &rollout.workdir)
    );
    std::fs::write(&rollout.path, &complete[..complete.len() / 2])?;
    let started = Instant::now();
    let observed = rollout.observe(limits(2, 50), "printf never");
    let waited = started.elapsed();
    assert_ne!(
        observed,
        rollout.proven(),
        "a partial record is never trusted"
    );
    assert!(
        waited >= Duration::from_millis(100),
        "two retries of 50 ms each, waited {waited:?}"
    );
    assert!(
        waited < Duration::from_millis(100) + Duration::from_secs(2),
        "the wait is bounded by the budget, waited {waited:?}"
    );
    Ok(())
}

#[test]
fn an_over_cap_rollout_refuses_without_retrying() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let complete = format!(
        "{}\n",
        pending_call("pending-1", "printf large", &rollout.workdir)
    );
    std::fs::write(&rollout.path, &complete)?;
    let limits = CodexObservationLimits::from_values(&Map::from_iter([
        (RETRIES.to_owned(), json!(5)),
        (INTERVAL.to_owned(), json!(1000)),
        (
            "codex_hook_observations.pending_bytes".to_owned(),
            json!(16),
        ),
    ]));
    let started = Instant::now();
    let observed = rollout.observe(limits, "printf large");
    let waited = started.elapsed();
    assert_eq!(observed, None, "an over-cap rollout proves nothing");
    assert!(
        waited < Duration::from_millis(1000),
        "a refusal a re-read cannot change answers at once, not after the 5 s budget; \
         waited {waited:?}"
    );
    Ok(())
}

#[test]
fn an_ambiguous_match_refuses_without_retrying() -> std::io::Result<()> {
    let rollout = Rollout::new("")?;
    let first = pending_call("pending-1", "printf twice", &rollout.workdir);
    let second = pending_call("pending-2", "printf twice", &rollout.workdir);
    std::fs::write(&rollout.path, format!("{first}\n{second}\n"))?;
    let started = Instant::now();
    let observed = rollout.observe(limits(5, 200), "printf twice");
    let waited = started.elapsed();
    assert!(
        matches!(observed, Some(PendingShell::Refused { .. })),
        "two matching pending calls refuse: {observed:?}"
    );
    assert!(
        waited < Duration::from_millis(200),
        "an ambiguous match is not retryable, waited {waited:?}"
    );
    Ok(())
}

#[test]
fn the_retry_keys_validate_inside_their_caps() {
    use gobby_runtime::json::parse;
    use gobby_runtime::validation::validate_value;
    let value = |text: &str| parse(text.as_bytes()).expect("json literal");
    for (key, accepted, refused) in [
        (RETRIES, ["0", "2", "5"], ["6", "-1", "2.5"]),
        (INTERVAL, ["0", "200", "1000"], ["1001", "-1", "0.5"]),
    ] {
        for input in accepted {
            assert!(
                validate_value(key, &value(input)).is_ok(),
                "{key} refused {input}"
            );
        }
        for input in refused {
            let error = validate_value(key, &value(input))
                .expect_err(&format!("{key} accepted {input}"))
                .to_string();
            assert!(error.contains(key), "{key} refusal names the key: {error}");
        }
    }
}
