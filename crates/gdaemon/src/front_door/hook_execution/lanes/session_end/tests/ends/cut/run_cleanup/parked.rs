//! The reap of runs a daemon stop parked. Python's rows are in
//! `tests/agents/test_lifecycle_monitor.py` and `tests/agents/test_resume_placement.py`.

use gobby_agents::messaging::admission::{DefinitionFacts, DefinitionSource};
use gobby_agents::run_process::{Processes, TERM_GRACE};
use gobby_agents::runs::RunRowRead;
use gobby_agents::runs::completion::ComposedResult;
use gobby_agents::runs::store::HubRuns;
use gobby_agents::termination_execution::{Execution, KillMode};
use gobby_agents::termination_requests::{AdmittedKill, KillSignal, KillStatus};
use gobby_core::domain_error::DomainError;

use super::*;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const REFUSED: &str = "resume_agent_definition_unavailable: fixture";

/// No caller is bound, so no definition is read.
struct NoDefinitions;

impl DefinitionSource for NoDefinitions {
    fn enabled<'a>(
        &'a self,
        _: &'a str,
        _: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async { Ok(None) })
    }
}

fn sink() -> StatusSink {
    Arc::new(|_| {})
}

/// Parks the fixture's run, which ended `hours` ago and whose terminal has exited.
async fn park(fixture: &Fixture, hours: u32) -> anyhow::Result<()> {
    seed_runs(fixture).await?;
    fixture.seed_pane().await?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET terminal_id = '{PANE}' WHERE id = '{RUN}'"
        ))
        .await?;
    let sink = sink();
    let parked = fixture
        .pool
        .fenced_transaction(None, async |tx| {
            park_run_in(tx, uuid(HUB), uuid(RUN), uuid(PANE), &sink).await
        })
        .await
        .map_err(|error| anyhow::anyhow!("park fixture: {error:?}"))?;
    anyhow::ensure!(parked, "the run is parked");
    fixture
        .sql(&format!(
            "UPDATE terminals SET state = 'exited', agent_run_id = '{RUN}' WHERE id = '{PANE}';
             UPDATE agent_runs SET completed_at = now() - interval '{hours} hours'
             WHERE id = '{RUN}'"
        ))
        .await
}

/// The daemon's own cleanup over `delivery`.
fn cleanup(
    fixture: &Fixture,
    delivery: Arc<dyn CompletionDelivery>,
) -> anyhow::Result<Arc<RunCleanup>> {
    installed(handles(Arc::clone(&fixture.pool), &fixture.homes), delivery)
        .get::<RunCleanup>()
        .context("the cleanup")
}

async fn reap(fixture: &Fixture, delivery: Arc<dyn CompletionDelivery>) -> anyhow::Result<usize> {
    cleanup(fixture, delivery)?
        .reap_daemon_stop_orphans(&sink(), uuid(HUB), DAY, 100)
        .await
        .map_err(|error| anyhow::anyhow!("reap: {error:?}"))
}

/// Whether the run is marked as reaped, and its session's status.
async fn reaped(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT jsonb_build_array(
                 COALESCE(r.resume_metadata_json ->> 'daemon_stop_orphan_reaped_at', '') <> '',
                 s.status)
             FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id WHERE r.id = $1",
            RUN,
        )
        .await
}

fn handed_off(reason: &str, message: &str) -> CompletionHandoff {
    CompletionHandoff::Composed {
        run_id: uuid(RUN),
        result: Some(ComposedResult {
            status: "cancelled".into(),
            run_id: uuid(RUN),
            dirty_paths: None,
            terminal_reason: Some(reason.into()),
            incomplete_step: None,
            remediation: None,
            signoff_message: None,
            error: None,
        }),
        message: message.into(),
    }
}

fn expired() -> CompletionHandoff {
    let message = format!("Agent {RUN} recovery window expired");
    handed_off("daemon_stop", &message)
}

#[test]
fn the_orphan_monitor_reaps_an_expired_run_once() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 25).await?;
        let deliveries = Arc::new(Deliveries::default());
        let extensions = installed(
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            deliveries.clone(),
        );
        let entry = crate::periodic::natives::registered()
            .find(|entry| entry.group == "agent-monitor" && entry.step == "daemon-stop-orphans")
            .expect("missing native orphan-reaper entry");
        let step = build(&fixture, extensions, entry.construct)?;
        let (_stop, stopped) = tokio::sync::watch::channel(false);

        let first = step
            .run(gobby_core::periodic::NativeStop(stopped.clone()))
            .await;
        assert!(first.ok, "{:?}", first.error);
        assert_eq!(first.count, Some(1));
        assert_eq!(reaped(&fixture).await?, json!([true, "expired"]));
        let second = step.run(gobby_core::periodic::NativeStop(stopped)).await;
        assert!(second.ok, "{:?}", second.error);
        assert_eq!(second.count, Some(0));
        assert_eq!(deliveries.handoffs(), [expired()]);
        Ok(())
    })
}

#[test]
fn a_parked_run_whose_window_is_over_is_handed_off_once_and_released() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 25).await?;
        let deliveries = Arc::new(Deliveries::default());

        assert_eq!(reap(&fixture, deliveries.clone()).await?, 1);

        assert_eq!(deliveries.handoffs(), [expired()]);
        assert_eq!(held(&fixture, RUN).await?, nothing("cancelled"));
        assert_eq!(reaped(&fixture).await?, json!([true, "expired"]));
        let other = held(&fixture, OTHER_RUN).await?;
        assert_eq!(other, everything("running", OTHER_RUN));

        assert_eq!(reap(&fixture, deliveries.clone()).await?, 0);
        assert_eq!(deliveries.handoffs(), [expired()]);
        Ok(())
    })
}

#[test]
fn a_run_whose_relaunch_was_refused_is_handed_off_with_its_error() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 1).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET error = '{REFUSED}',
                     resume_metadata_json = resume_metadata_json || jsonb_build_object(
                         'daemon_stop_orphan_reap_requested_at', '2026-12-01T00:00:00+00:00')
                 WHERE id = '{RUN}'"
            ))
            .await?;
        let deliveries = Arc::new(Deliveries::default());

        assert_eq!(reap(&fixture, deliveries.clone()).await?, 1);

        let refused = handed_off("agent_definition_unavailable", REFUSED);
        assert_eq!(deliveries.handoffs(), [refused]);
        assert_eq!(reaped(&fixture).await?, json!([true, "expired"]));
        Ok(())
    })
}

#[test]
fn a_parked_run_that_cannot_be_read_does_not_stop_the_others() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 25).await?;
        // The older run comes first. Its metadata is no object, so nothing may write over it.
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'cancelled', terminal_reason = 'daemon_stop',
                     completed_at = now() - interval '30 hours', resume_metadata_json = '[1]'
                 WHERE id = '{OTHER_RUN}'"
            ))
            .await?;
        let deliveries = Arc::new(Deliveries::default());

        assert_eq!(reap(&fixture, deliveries.clone()).await?, 1);

        assert_eq!(deliveries.runs(), [uuid(RUN)]);
        assert_eq!(reaped(&fixture).await?, json!([true, "expired"]));
        Ok(())
    })
}

#[test]
fn a_refused_hand_off_does_not_keep_a_reap_back() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 25).await?;
        assert_eq!(reap(&fixture, Arc::new(Closed)).await?, 1);
        assert_eq!(held(&fixture, RUN).await?, nothing("cancelled"));
        assert_eq!(reaped(&fixture).await?, json!([true, "expired"]));
        Ok(())
    })
}

#[test]
fn a_parked_run_within_its_window_keeps_what_it_resumes_with() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 1).await?;
        let before = (held(&fixture, RUN).await?, reaped(&fixture).await?);
        let deliveries = Arc::new(Deliveries::default());

        assert_eq!(reap(&fixture, deliveries.clone()).await?, 0);

        assert!(deliveries.runs().is_empty());
        let after = (held(&fixture, RUN).await?, reaped(&fixture).await?);
        assert_eq!(after, before);
        Ok(())
    })
}

#[test]
fn a_kill_reaps_a_parked_run_at_once_unless_it_does_not_stop() -> anyhow::Result<()> {
    run(async |fixture| {
        park(&fixture, 1).await?;
        let row = fixture
            .pool
            .read_snapshot(async |tx| HubRuns.run_row(tx, uuid(RUN)).await)
            .await
            .map_err(|error| anyhow::anyhow!("run row: {error:?}"))?
            .context("the parked run")?;
        let kill = AdmittedKill {
            run: row,
            signal: KillSignal::Term,
            status: KillStatus::Cancelled,
        };
        let deliveries = Arc::new(Deliveries::default());
        let cleanup = cleanup(&fixture, deliveries.clone())?;
        let probes = AtomicUsize::new(0);
        let terminal = SweepPane {
            presence: Presence::Absent,
            probes: &probes,
        };
        let sessions = sink();
        for (stop, handoffs) in [(false, vec![]), (true, vec![expired()])] {
            let execution = Execution {
                pool: &fixture.pool,
                definitions: &NoDefinitions,
                terminal: &terminal,
                delivery: &*deliveries,
                sessions: &sessions,
                machine_id: uuid(HUB),
                held_terminals: &[],
            };
            let processes = Processes {
                table: &SystemProcesses,
                grace: TERM_GRACE,
            };
            let mode = KillMode { debug: false, stop };
            let answer = cleanup
                .kill(execution, None, processes, None, &kill, mode)
                .await;
            assert!(matches!(answer, Ok(Ok(_))), "stop {stop}: {answer:?}");
            assert_eq!(deliveries.handoffs(), handoffs, "stop {stop}");
        }
        assert_eq!(reaped(&fixture).await?, json!([true, "expired"]));
        Ok(())
    })
}
