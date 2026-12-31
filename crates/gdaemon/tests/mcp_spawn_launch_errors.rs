//! What a failed launch on this machine leaves in the answer, the run and the log.

use std::io::Write;

use super::*;

const SECRET: &str = "launch-fixture-secret";
/// What a failed preparation reports.
pub(super) const PREPARATION_DETAIL: &str =
    "synthetic step: /synthetic/path is missing, password=launch-fixture-secret";
const NOT_STARTED: &str = "Agent launch failed before startup";
/// The longest launch error that a run keeps.
const LIMIT: usize = 1_024;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Failed {
    run: Uuid,
    answer: Value,
    /// The reasoning that a started spawn with the same arguments answers.
    reasoning: Value,
    stored: String,
    log: String,
}

impl Failed {
    /// Python's answer for a launch that did not start (`_execution.py`, `_finalize_spawn`).
    fn assert_answer(&self, error: &str) {
        assert_eq!(
            self.answer,
            json!({
                "success": false,
                "error": error,
                "run_id": self.run,
                "worktree_id": null,
                "branch_name": null,
                "reasoning": self.reasoning,
            })
        );
        assert_eq!(self.stored, error);
    }

    fn assert_no_secret(&self) {
        for text in [&self.answer.to_string(), &self.stored, &self.log] {
            assert!(!text.contains(SECRET), "{text}");
        }
    }
}

fn failed(io: FakeIo) -> Result<Failed> {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);
    fixture_with_binding(io, async |pool, registry, _, binding, _| {
        let answer = call(registry, PARENT, spawn_arguments()).await?;
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "error").await?;
        let stored = pool
            .get()
            .await?
            .query_one("SELECT error FROM agent_runs WHERE id = $1", &[&run])
            .await?
            .try_get(0)?;
        let log = String::from_utf8(log.0.lock().unwrap().clone())?;

        let started = Arc::new(FakeIo::default());
        binding.send_replace(Some(test_host(pool, &started)?));
        let reasoning = call(registry, PARENT, spawn_arguments()).await?["reasoning"].clone();
        anyhow::ensure!(reasoning.is_object(), "a started spawn names its reasoning");
        Ok(Failed {
            run,
            answer,
            reasoning,
            stored,
            log,
        })
    })
}

#[test]
fn a_refused_launch_is_answered_with_its_reason() -> Result<()> {
    let refused = failed(FakeIo {
        hub_refuses: true,
        refusal_text: Some(format!(
            "Synthetic refusal: {FIXTURE_PROMPT} password={SECRET}"
        )),
        ..FakeIo::default()
    })?;
    refused.assert_no_secret();
    refused.assert_answer("Synthetic refusal: [redacted prompt] password=<redacted>");
    Ok(())
}

#[test]
fn a_long_refusal_is_bounded() -> Result<()> {
    let refused = failed(FakeIo {
        hub_refuses: true,
        refusal_text: Some(format!("Synthetic refusal: {}", "x".repeat(4 * LIMIT))),
        ..FakeIo::default()
    })?;
    assert!(refused.stored.starts_with("Synthetic refusal: xxx"));
    assert!(refused.stored.chars().count() <= LIMIT);
    refused.assert_answer(&refused.stored);
    Ok(())
}

#[test]
fn a_refusal_without_a_reason_keeps_the_fixed_text() -> Result<()> {
    let refused = failed(FakeIo {
        hub_refuses: true,
        refusal_text: Some(String::new()),
        ..FakeIo::default()
    })?;
    refused.assert_answer(NOT_STARTED);
    Ok(())
}

#[test]
fn a_failed_preparation_names_its_reason_and_logs_the_detail() -> Result<()> {
    let refused = failed(FakeIo {
        prepare_refuses: true,
        ..FakeIo::default()
    })?;
    refused.assert_no_secret();
    refused.assert_answer("Agent launch preparation failed: prepare_failed");
    let run = refused.run.to_string();
    let line = refused
        .log
        .lines()
        .find(|line| line.contains(&run) && line.contains("Agent launch preparation failed"))
        .expect("the daemon log names the failed preparation");
    for part in [
        "prepare_failed",
        "/synthetic/path is missing",
        "password=<redacted>",
    ] {
        assert!(line.contains(part), "{line}");
    }
    Ok(())
}

#[test]
fn a_lost_launch_reply_is_answered_as_in_doubt() -> Result<()> {
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let answer = call(registry, PARENT, spawn_arguments()).await?;
            assert_eq!(answer["success"], false, "{answer}");
            assert_eq!(answer["error_code"], "spawn_in_doubt");
            let run = read_id(&answer, "run_id");
            wait_for_status(pool, run, "pending").await?;
            assert_eq!(io.hub.load(Ordering::SeqCst), 1);
            Ok(())
        },
    )
}
