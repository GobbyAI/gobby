//! What a failed launch on this machine leaves in the answer, the run and the log.

use std::io::Write;

use anyhow::Context as _;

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

#[derive(Clone, Copy, PartialEq)]
enum Seat {
    Unplaced,
    Placed,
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
    /// Python answers a spawn without a placement before its launch (`_implementation.py`,
    /// `start_background`), so the failure is only in the run and the log.
    fn assert_starting(&self, error: &str) {
        assert_eq!(self.answer["success"], true, "{}", self.answer);
        assert_eq!(self.answer["status"], "starting", "{}", self.answer);
        assert_eq!(self.stored, error);
    }

    /// Python waits for the launch of a placed spawn (`_placement.py`, `run_placed_spawn`) and
    /// answers its failure (`_execution.py`, `finalize_executed_spawn`).
    fn assert_answered(&self, error: &str) {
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

    fn assert_preparation_logged(&self) {
        let run = self.run.to_string();
        let line = self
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
    }
}

fn failed(seat: Seat, io: FakeIo) -> Result<Failed> {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, binding, _| {
        let started = call(registry, PARENT, spawn_arguments()).await?;
        wait_for_status(pool, read_id(&started, "run_id"), "running").await?;
        let reasoning = started["reasoning"].clone();
        anyhow::ensure!(reasoning.is_object(), "a started spawn names its reasoning");

        let io = Arc::new(io);
        let args = if seat == Seat::Placed {
            codex_prompt::placed_spawn(pool, binding, &io).await?
        } else {
            binding.send_replace(Some(test_host(pool, &io)?));
            spawn_arguments()
        };
        let answer = call(registry, PARENT, args).await?;
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "error").await?;
        let stored = pool
            .get()
            .await?
            .query_one("SELECT error FROM agent_runs WHERE id = $1", &[&run])
            .await?
            .try_get(0)?;
        let log = String::from_utf8(log.0.lock().unwrap().clone())?;
        Ok(Failed {
            run,
            answer,
            reasoning,
            stored,
            log,
        })
    })
}

fn refusal_with_a_secret() -> FakeIo {
    FakeIo {
        hub_refuses: true,
        refusal_text: Some(format!(
            "Synthetic refusal: {FIXTURE_PROMPT} password={SECRET}"
        )),
        ..FakeIo::default()
    }
}

fn failed_preparation() -> FakeIo {
    FakeIo {
        prepare_refuses: true,
        ..FakeIo::default()
    }
}

#[test]
fn a_refused_launch_keeps_its_reason_in_the_run() -> Result<()> {
    let refused = failed(Seat::Unplaced, refusal_with_a_secret())?;
    refused.assert_no_secret();
    refused.assert_starting("Synthetic refusal: [redacted prompt] password=<redacted>");
    Ok(())
}

#[test]
fn a_refused_placed_launch_is_answered_with_its_reason() -> Result<()> {
    let refused = failed(Seat::Placed, refusal_with_a_secret())?;
    refused.assert_no_secret();
    refused.assert_answered("Synthetic refusal: [redacted prompt] password=<redacted>");
    Ok(())
}

#[test]
fn a_long_refusal_is_bounded() -> Result<()> {
    let refused = failed(
        Seat::Unplaced,
        FakeIo {
            hub_refuses: true,
            refusal_text: Some(format!("Synthetic refusal: {}", "x".repeat(4 * LIMIT))),
            ..FakeIo::default()
        },
    )?;
    assert!(refused.stored.starts_with("Synthetic refusal: xxx"));
    assert!(refused.stored.chars().count() <= LIMIT);
    refused.assert_starting(&refused.stored);
    Ok(())
}

#[test]
fn a_refusal_without_a_reason_keeps_the_fixed_text() -> Result<()> {
    let refused = failed(
        Seat::Unplaced,
        FakeIo {
            hub_refuses: true,
            refusal_text: Some(String::new()),
            ..FakeIo::default()
        },
    )?;
    refused.assert_starting(NOT_STARTED);
    Ok(())
}

#[test]
fn a_failed_preparation_names_its_reason_and_logs_the_detail() -> Result<()> {
    let refused = failed(Seat::Unplaced, failed_preparation())?;
    refused.assert_no_secret();
    refused.assert_starting("Agent launch preparation failed: prepare_failed");
    refused.assert_preparation_logged();
    Ok(())
}

#[test]
fn a_failed_placed_preparation_is_answered_with_its_reason() -> Result<()> {
    let refused = failed(Seat::Placed, failed_preparation())?;
    refused.assert_no_secret();
    refused.assert_answered("Agent launch preparation failed: prepare_failed");
    refused.assert_preparation_logged();
    Ok(())
}

/// Python's answer for a placed spawn that started (`_response.py`, `build_spawn_response`).
#[test]
fn a_started_placed_launch_is_answered_as_recorded() -> Result<()> {
    let recording: Value = serde_json::from_str(LOCAL)?;
    let case = recording["cases"]
        .as_array()
        .and_then(|cases| {
            cases
                .iter()
                .find(|case| case["id"] == "local-placed-launch")
        })
        .expect("the recorded placed launch");
    let mut expected = case["expect"]["result"]["spawn"].clone();
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, binding, _| {
        let started = call(registry, PARENT, spawn_arguments()).await?;
        wait_for_status(pool, read_id(&started, "run_id"), "running").await?;
        pool.get()
            .await?
            .execute(
                "UPDATE machines SET ref = 0 WHERE id = $1::text::uuid",
                &[&MACHINE],
            )
            .await?;

        let launch = Arc::new(Pause::default());
        let io = Arc::new(FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            ..FakeIo::default()
        });
        let args = codex_prompt::placed_spawn(pool, binding, &io).await?;
        // Only a live terminal takes its pane, so it is live before the launch answers.
        let live = async {
            tokio::time::timeout(Duration::from_secs(10), launch.entered.notified()).await?;
            let run = io.last_launch().expect("the held launch").run_id;
            relaunch::promote_terminal(pool, run).await?;
            launch.release.notify_one();
            anyhow::Ok(())
        };
        let (answer, live) = tokio::join!(call(registry, PARENT, args), live);
        let answer = answer?;
        live.with_context(|| format!("the placed launch answered {answer}"))?;

        let run = read_id(&answer, "run_id");
        let child = read_id(&answer, "child_session_id");
        for name in ["run_id", "agent_run_id"] {
            expected[name] = json!(run);
        }
        expected["child_session_id"] = json!(child);
        expected["terminal_id"] = json!(relaunch::terminal_of(pool, run).await?);
        expected["message"] = json!(format!("codex agent spawned with session {child}"));
        // The synthetic launcher and definition name these two.
        expected["status"] = json!("running");
        expected["reasoning"] = started["reasoning"].clone();
        assert_eq!(answer, expected);
        Ok(())
    })
}

#[test]
fn a_lost_launch_reply_keeps_the_run_pending() -> Result<()> {
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let answer = call(registry, PARENT, spawn_arguments()).await?;
            assert_eq!(answer["success"], true, "{answer}");
            assert_eq!(answer["status"], "starting", "{answer}");
            let run = read_id(&answer, "run_id");
            lifecycle::wait_for_phase(pool, run, "uncertain").await?;
            wait_for_status(pool, run, "pending").await?;
            assert_eq!(io.hub.load(Ordering::SeqCst), 1);
            Ok(())
        },
    )
}
