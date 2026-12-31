//! A queued session end whose transcript flush or count does not finish (#27453).
//!
//! The replay bounds both transcript waits so it can settle the run. If the replay deadline
//! interrupts cleanup or acknowledgement, the next pass retires the envelope without counting again.
//! A count that was cut says nothing about the run's activity.

use std::time::Instant;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_ingress::adapter_execution::AdapterExecution;
use tokio::sync::{mpsc, watch};

use super::super::super::live_message;
use super::super::decision::seed_step;
use super::super::sweep::hook_delivery;
use super::*;
use crate::hook_inbox_drain::BARRIER_BUDGET;
use crate::lifecycle::worker_exchange::ExchangeDriver;
use crate::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use crate::lifecycle::worker_ops::{StopFlag, WorkerOpClient, WorkerOps};

const FLUSH_CUT: &str = "SessionEnd flush timed out";
const COUNT_CUT: &str = "SessionEnd could not count the transcript";
const NO_ACTIVITY: &str = "Agent completed with no activity";
/// The replay's own time limit, in seconds.
const WHOLE_BUDGET: f64 = 5.0;
/// For the rows that check only the outcome: a loaded host can need over 2 s to record it.
const OUTCOME_RESERVE: f64 = 4.0;
/// For the row whose count must finish after a cut flush. Less a reserve of 3 s it ends the waits
/// after 5 s, so a loaded host has time to count and a flush that ignores that end still takes it all.
const COUNTED_BUDGET: Duration = Duration::from_secs(8);

/// Which waits of the end never finish.
#[derive(Clone, Copy, Default)]
struct Hangs {
    flush: bool,
    count: bool,
}

const BOTH: Hangs = Hangs {
    flush: true,
    count: true,
};
const COUNT: Hangs = Hangs {
    flush: false,
    count: true,
};
const FLUSH: Hangs = Hangs {
    flush: true,
    count: false,
};

/// A worker that never answers. The flush waits for it to mirror the transcript.
struct Silent;

impl WorkerChannel for Silent {
    async fn exchange(&mut self, _: &[u8], _: usize) -> Result<Vec<u8>, ChannelError> {
        std::future::pending().await
    }
}

/// A lifetime whose end meets `hangs`, and the driver of its worker, which must outlive the end.
/// A hanging flush has an unread answer in the transcript.
async fn lifetime(
    fixture: &Fixture,
    hangs: Hangs,
    reserve: Option<f64>,
) -> anyhow::Result<(Lifetime, Option<ExchangeDriver>)> {
    let (handles, processor, driver) = lifetime_parts(fixture, hangs, reserve).await?;
    let hold = hangs.count.then_some(Hold::Count);
    let lifetime = Lifetime::over(fixture, hold, handles, processor)?;
    Ok((lifetime, driver))
}

async fn queued_lifetime(
    fixture: &Fixture,
    hangs: Hangs,
    reserve: Option<f64>,
) -> anyhow::Result<(Lifetime, Option<ExchangeDriver>)> {
    bind_replay_pane(fixture).await?;
    let (handles, processor, driver) = lifetime_parts(fixture, hangs, reserve).await?;
    let hold = hangs.count.then_some(Hold::Count);
    let budget = match (hangs.flush, hangs.count) {
        (true, false) => COUNTED_BUDGET,
        (false, false) => REPLAY_GUARD,
        _ => BARRIER_BUDGET,
    };
    let lifetime = dead_replay_lifetime(fixture, hold, handles, processor, budget)?;
    Ok((lifetime, driver))
}

async fn lifetime_parts(
    fixture: &Fixture,
    hangs: Hangs,
    reserve: Option<f64>,
) -> anyhow::Result<(LaneHandles, Option<Arc<Processor>>, Option<ExchangeDriver>)> {
    let mut handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
    if let Some(reserve) = reserve {
        handles.config = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "hooks.blocking_call_reserve".into(),
                json!(reserve),
            )])),
        })
        .1;
    }
    let (mut processor, mut driver) = (None, None);
    if hangs.flush {
        let (retire, _) = mpsc::unbounded_channel();
        let session = WorkerSession::new(1).map_err(|_| anyhow::anyhow!("a nonzero generation"))?;
        let (silent, client) = ExchangeDriver::spawn(Silent, session, retire.clone());
        let ops = WorkerOpClient::new(client, silent.generation(), StopFlag::new(), retire);
        let own = processor_with(&handles, WorkerOps::new(watch::channel(Some(ops)).1))
            .context("the processor")?;
        live_message(&own, &fixture.homes).await?;
        (processor, driver) = (Some(own), Some(silent));
    }
    Ok((handles, processor, driver))
}

/// A managed run whose end has everything to clean up. `activity` is what its rows count.
async fn seed(fixture: &Fixture, activity: bool, text: Option<&str>) -> anyhow::Result<()> {
    seed_dead_run(fixture).await?;
    // A finished step workflow: one that cannot be read or is unfinished decides the run by itself.
    seed_step(
        fixture,
        r#"{"steps": [{"name": "polish"}], "exit_condition": "vars.finished"}"#,
    )
    .await?;
    fixture
        .seed_variables(json!({EPIC: "/end-lane/epic", "finished": true}))
        .await?;
    let label = format!("interactive:planning-in-progress:{SESSION}");
    fixture.seed_task(json!([label, "retained"])).await?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}';
             INSERT INTO task_dispatch_mutex
                 (task_id, lease_until, lease_holder, run_id, action_kind)
             VALUES ('{TASK}', now() + interval '10 minutes', 'end-lane', '{RUN}', 'spawn')"
        ))
        .await?;
    let counts: [i32; 2] = if activity { [3, 2] } else { [0, 0] };
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET tool_call_count = $2, turn_count = $3, summary_markdown = $4
             WHERE id = $1",
            &[&uuid(SESSION), &counts[0], &counts[1], &text],
        )
        .await?;
    Ok(())
}

/// What this process logs from here on. The pass runs on worker threads, so the subscriber is the
/// process's own; nextest gives each row its process.
fn logs() -> anyhow::Result<tempfile::NamedTempFile> {
    let logs = tempfile::NamedTempFile::new()?;
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(Mutex::new(logs.reopen()?))
        .try_init()
        .map_err(|error| anyhow::anyhow!("another subscriber is set: {error}"))?;
    Ok(logs)
}

/// The log so far, also printed: an end only logs the step that failed.
fn logged(logs: &tempfile::NamedTempFile) -> anyhow::Result<String> {
    let logs = std::fs::read_to_string(logs.path())?;
    println!("{logs}");
    Ok(logs)
}

/// The first pass settles the run. One later pass may finish cleanup or archive the envelope.
/// Check one warning per cut wait and return the settled run.
async fn settles_after_bounded_waits(
    fixture: &Fixture,
    hangs: Hangs,
    reserve: Option<f64>,
) -> anyhow::Result<Value> {
    let logs = logs()?;
    let queued = spool(fixture)?;
    let envelope = std::fs::read(&queued)?;
    let (lifetime, _driver) = queued_lifetime(fixture, hangs, reserve).await?;
    let first = lifetime.pass().await?;
    let (committed_run, archive_superseded) = if (hangs.flush || hangs.count) && first == (0, 1) {
        assert!(queued.exists(), "the original end remains queued");
        let committed = rows(fixture).await?;
        assert_eq!(committed["session"]["status"], "expired");
        let pending = &committed["session"]["pending_session_end"];
        if !pending.is_null() {
            assert_eq!(pending["spool_key"], ENVELOPE);
        }
        assert!(matches!(
            committed["run"]["status"].as_str(),
            Some("success" | "error")
        ));
        (Some(committed["run"].clone()), pending.is_null())
    } else {
        assert_eq!(first, (1, 0), "the first pass settles the end");
        (None, false)
    };
    if committed_run.is_some() {
        assert_eq!(
            lifetime.pass().await?,
            (1, 0),
            "one more pass retires the envelope"
        );
    }
    let logs = logged(&logs)?;
    assert_eq!(lifetime.end.decisions_started.load(Ordering::Relaxed), 1);
    assert!(!queued.exists());
    let quarantine = inbox(fixture).join("quarantine");
    if archive_superseded {
        assert_eq!(quarantined(fixture)?, [json!("superseded_hook")]);
        let mut payloads = 0;
        for entry in std::fs::read_dir(quarantine)? {
            let path = entry?.path();
            if !path.to_string_lossy().ends_with(".meta.json") {
                assert_eq!(std::fs::read(path)?, envelope);
                payloads += 1;
            }
        }
        assert_eq!(payloads, 1, "only the original envelope is archived");
    } else {
        assert!(!quarantine.exists(), "nothing is archived");
    }

    let settled = rows(fixture).await?;
    assert_eq!(settled["session"]["status"], "expired");
    assert_eq!(settled["session"]["pending_session_end"], Value::Null);
    if let Some(run) = committed_run {
        for field in [
            "status",
            "result",
            "error",
            "tool_calls_count",
            "turns_used",
        ] {
            assert_eq!(
                settled["run"][field], run[field],
                "cleanup preserves {field}"
            );
        }
    }
    assert_eq!(settled["task"]["labels"], json!(["retained"]));
    assert_eq!(fixture.steps(SESSION).await?, 0);
    assert!(fixture.variables().await?[EPIC].is_null());
    let leases = fixture
        .json(
            "SELECT to_jsonb(count(*)) FROM task_dispatch_mutex WHERE task_id = $1",
            TASK,
        )
        .await?;
    assert_eq!(leases, 0, "the dispatch lease is released");
    assert_eq!(lifetime.deliveries.runs(), [uuid(RUN)], "settled once");
    for (hung, warning) in [(hangs.flush, FLUSH_CUT), (hangs.count, COUNT_CUT)] {
        assert_eq!(
            logs.matches(warning).count(),
            usize::from(hung),
            "{warning}"
        );
    }
    Ok(settled["run"].clone())
}

fn error(run: &Value) -> &str {
    run["error"].as_str().unwrap_or_default()
}

/// Control: nothing hangs.
#[test]
fn a_queued_end_settles_its_run_and_cleans_up() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, true, Some("done")).await?;
        let run = settles_after_bounded_waits(&fixture, Hangs::default(), None).await?;
        assert_eq!(run["status"], "success", "{run}");
        Ok(())
    })
}

/// RED: the replay is cut in the count.
#[test]
fn a_queued_end_whose_count_hangs_still_settles() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, true, Some("done")).await?;
        let run = settles_after_bounded_waits(&fixture, COUNT, Some(OUTCOME_RESERVE)).await?;
        assert_eq!(run["status"], "success", "{run}");
        Ok(())
    })
}

/// RED: the replay is cut in the flush. The rows show no activity, so the run completes only if
/// the flush left the count its time.
#[test]
fn a_queued_end_whose_flush_hangs_still_counts_the_transcript() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, false, None).await?;
        // Shorter than OUTCOME_RESERVE: here the count must still finish before the cutoff.
        let run = settles_after_bounded_waits(&fixture, FLUSH, Some(3.0)).await?;
        assert_eq!(run["status"], "success", "{run}");
        Ok(())
    })
}

/// RED: the replay is cut in the flush. The two waits share one end.
#[test]
fn a_queued_end_whose_flush_and_count_hang_still_settles() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, true, Some("done")).await?;
        let run = settles_after_bounded_waits(&fixture, BOTH, Some(OUTCOME_RESERVE)).await?;
        assert_eq!(run["status"], "success", "{run}");
        Ok(())
    })
}

/// RED: the replay is cut in the flush. A reserve as long as the replay's limit leaves the waits
/// no time, and the end still settles.
#[test]
fn a_reserve_of_the_whole_budget_leaves_the_end_its_time() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, true, Some("done")).await?;
        let run = settles_after_bounded_waits(&fixture, BOTH, Some(WHOLE_BUDGET)).await?;
        assert_eq!(run["status"], "success", "{run}");
        Ok(())
    })
}

/// RED: the replay is cut in the count. The rows count nothing, but the session left a result.
#[test]
fn a_cut_count_completes_a_run_that_left_a_result() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, false, Some("done")).await?;
        let run = settles_after_bounded_waits(&fixture, COUNT, Some(OUTCOME_RESERVE)).await?;
        assert_eq!(run["status"], "success", "{run}");
        assert_eq!(run["result"], "done", "{run}");
        assert_eq!(run["tool_calls_count"], 0, "{run}");
        assert_eq!(run["turns_used"], 0, "{run}");
        Ok(())
    })
}

async fn fails_with_activity_unknown(fixture: &Fixture, text: Option<&str>) -> anyhow::Result<()> {
    let run = settles_after_bounded_waits(fixture, COUNT, Some(OUTCOME_RESERVE)).await?;
    assert_eq!(run["status"], "error", "{run}");
    let error = error(&run);
    assert!(error.contains("could not be counted in time"), "{error}");
    assert!(error.contains("activity unknown"), "{error}");
    assert!(!error.contains(NO_ACTIVITY), "{error}");
    if let Some(text) = text {
        assert!(!error.contains(text), "{error}");
    }
    Ok(())
}

/// RED: the replay is cut in the count.
#[test]
fn a_cut_count_fails_a_run_without_a_result_as_unknown() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, false, None).await?;
        fails_with_activity_unknown(&fixture, None).await
    })
}

/// RED: the replay is cut in the count. An auth prompt is no result.
#[test]
fn a_cut_count_fails_a_run_at_an_auth_prompt_as_unknown() -> anyhow::Result<()> {
    run(async |fixture| {
        let prompt = Some("Please run /login");
        seed(&fixture, false, prompt).await?;
        fails_with_activity_unknown(&fixture, prompt).await
    })
}

/// Control: the transcript holds no answer, and the count says so. The result text changes nothing.
#[test]
fn a_finished_count_of_nothing_still_fails_the_run() -> anyhow::Result<()> {
    run(async |fixture| {
        seed(&fixture, false, Some("done")).await?;
        let run = settles_after_bounded_waits(&fixture, Hangs::default(), None).await?;
        assert_eq!(run["status"], "error", "{run}");
        assert!(error(&run).starts_with(NO_ACTIVITY), "{run}");
        Ok(())
    })
}

/// Control: a transcript that cannot be read was not cut.
#[test]
#[cfg(unix)]
fn an_unreadable_transcript_still_fails_a_replayed_run() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    run(async |fixture| {
        seed(&fixture, false, Some("done")).await?;
        std::fs::set_permissions(
            &fixture.homes.transcript,
            std::fs::Permissions::from_mode(0o000),
        )?;
        let logs = logs()?;
        spool(&fixture)?;
        let (lifetime, _driver) = queued_lifetime(&fixture, Hangs::default(), None).await?;
        let pass = lifetime.pass().await?;
        logged(&logs)?;
        assert_eq!(pass, (1, 0));
        let run = rows(&fixture).await?["run"].clone();
        assert_eq!(run["status"], "error", "{run}");
        assert!(error(&run).starts_with(NO_ACTIVITY), "{run}");
        Ok(())
    })
}

/// The run after a direct end, which has no replay limit: the wait that hangs keeps its five
/// seconds. Both in one row would outlast the test runner's limit for a held output pipe, which
/// then fails another row.
async fn direct_end(fixture: &Fixture, hangs: Hangs, warning: &str) -> anyhow::Result<Value> {
    seed(fixture, false, Some("done")).await?;
    let (lifetime, _driver) = lifetime(fixture, hangs, None).await?;
    let own = handles(Arc::clone(&fixture.pool), &fixture.homes);
    let (_, delivery) = hook_delivery(fixture, own, None, &lifetime.deliveries)?;
    let logs = logs()?;
    let started = Instant::now();
    lifetime
        .door
        .execute(delivery)
        .await
        .map_err(|error| anyhow::anyhow!("the managed end was refused: {error:?}"))?;
    let took = started.elapsed();
    assert_eq!(logged(&logs)?.matches(warning).count(), 1, "{warning}");
    assert!(took >= Duration::from_secs(5), "{took:?}");
    Ok(rows(fixture).await?["run"].clone())
}

/// Control: the count follows the whole flush wait and finds the activity.
#[test]
fn a_direct_end_keeps_the_flush_wait() -> anyhow::Result<()> {
    run(async |fixture| {
        let run = direct_end(&fixture, FLUSH, FLUSH_CUT).await?;
        assert_eq!(run["status"], "success", "{run}");
        Ok(())
    })
}

/// Control: a run without counted activity fails as before.
#[test]
fn a_direct_end_keeps_the_count_wait_and_the_rule() -> anyhow::Result<()> {
    run(async |fixture| {
        let run = direct_end(&fixture, COUNT, COUNT_CUT).await?;
        assert_eq!(run["status"], "error", "{run}");
        assert!(error(&run).starts_with(NO_ACTIVITY), "{run}");
        Ok(())
    })
}
