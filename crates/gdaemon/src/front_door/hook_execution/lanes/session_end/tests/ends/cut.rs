//! r11: what the next lifetime's inbox drain does with a queued session end that a stop cut. Each
//! lifetime has its own door, stop control and drain over the one spool and database.

use std::path::PathBuf;
use std::sync::Mutex;

use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::unhealthy::process::SystemProcesses;
use gobby_agents::unhealthy::{DeadTerminal, Sweep, UnhealthyPorts, UnhealthySweep};
use gobby_core::family::Extensions;
use gobby_core::route_family::BoxFut;
use gobby_ingress::SessionAdmission;
use gobby_ingress::adapter_execution::AdapterExecution;
use gobby_ingress::seams::HandlerError;
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

use super::super::super::end_services;
use super::sweep::{Deliveries, hook_delivery, hook_door, project_dir, seed_dead_run};
use super::*;
use crate::front_door::hook_execution::HookExecution;
use crate::front_door::hook_execution::lanes::{LaneHandles, LaneOverrides};
use crate::front_door::hook_execution::replay::{ExecutionSlot, InboxReplay};
use crate::hook_flip_lifecycle::AdmittedDispatch;
use crate::hook_handlers::composer::end_ports::{EndDecision, EndRun, EndServices};
use crate::hook_handlers::session_end::SessionEndTerminal;
use crate::hook_inbox_drain::HubInboxDrain;
use crate::hook_receipt_ack::HubReceiptAck;
use crate::lifecycle::stop::control::StopControl;
use crate::periodic::unhealthy_agents::SweepHost;
use crate::unhealthy_ports;

mod waits;

const ENVELOPE: &str = "n-1767225600000-cut-end";
/// Later than the envelope's own time, so a recovery pass takes it.
const HORIZON: i64 = 1_767_225_660_000;
/// A hang guard, far above what any step here takes.
const PROMPT: Duration = Duration::from_secs(10);

/// Where a held end stops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// In its first step, before the status write.
    FirstStep,
    /// While the transcript verdict is still being prepared.
    Decision,
    /// At the first effect after the end's transaction commits.
    AfterCommit,
    /// Refuse one cleanup effect without hanging the adapter.
    RejectCleanup,
    /// In the transcript count of the run's decision. The decision itself goes on.
    Count,
}

/// The lane's own end services, which record each step. An end that reaches `hold` never
/// returns from it.
struct HeldEnd {
    services: Arc<dyn EndServices + Send + Sync>,
    /// What every blocking transcript read takes one of.
    permits: Arc<Semaphore>,
    hold: Option<Hold>,
    reached: Notify,
    steps: Mutex<Vec<String>>,
}

impl HeldEnd {
    fn count(&self, step: &str) -> usize {
        let steps = self.steps.lock().expect("steps");
        steps.iter().filter(|seen| seen.starts_with(step)).count()
    }

    async fn hold_at(&self, point: Hold) {
        if self.hold == Some(point) {
            self.reached.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

impl EndServices for HeldEnd {
    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.steps.lock().expect("steps").push(format!("{step:?}"));
        Box::pin(async move {
            self.hold_at(Hold::FirstStep).await;
            if matches!(&step, SessionEndStep::EnqueueAutoLink { .. }) {
                self.hold_at(Hold::AfterCommit).await;
            }
            if matches!(&step, SessionEndStep::ReleasePlanningLocks)
                && self.hold == Some(Hold::RejectCleanup)
            {
                return Err(HandlerError::SeamUnavailable {
                    message: "test planning release refused".into(),
                });
            }
            self.services.apply(owner, step).await
        })
    }

    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        self.services.attested_turns(owner)
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.services.workflow_cleanup_available()
    }

    fn wait_cutoff(&self) -> Option<std::time::Instant> {
        self.services.wait_cutoff()
    }

    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        self.services.live_terminal(owner)
    }

    fn admit_run<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        self.services.admit_run(owner)
    }

    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, HandlerError>> {
        Box::pin(async move {
            self.hold_at(Hold::Decision).await;
            let held = if self.hold == Some(Hold::Count) {
                self.permits.available_permits()
            } else {
                0
            };
            let _held = self
                .permits
                .acquire_many(u32::try_from(held).expect("a few permits"))
                .await
                .expect("open permits");
            self.services.decision(owner, run_id, attested_turns).await
        })
    }
}

struct EndOverride {
    end: Arc<HeldEnd>,
    processor: Option<Arc<Processor>>,
}

impl LaneOverrides for EndOverride {
    fn end_services(&self) -> Option<Arc<dyn EndServices + Send + Sync>> {
        Some(self.end.clone())
    }

    fn processor(&self) -> Option<Arc<Processor>> {
        self.processor.clone()
    }
}

/// One daemon lifetime's inbox drain, composed as production composes it.
struct Lifetime {
    end: Arc<HeldEnd>,
    stop: StopControl,
    deliveries: Arc<Deliveries>,
    drain: HubInboxDrain,
    /// The drain's dispatcher holds the door weakly.
    door: Arc<HookExecution>,
}

impl Lifetime {
    fn new(fixture: &Fixture, hold: Option<Hold>) -> anyhow::Result<Self> {
        let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        Self::over(fixture, hold, handles, None)
    }

    /// A lifetime over its own `handles`. `processor` stands in for the lane's own.
    fn over(
        fixture: &Fixture,
        hold: Option<Hold>,
        handles: LaneHandles,
        processor: Option<Arc<Processor>>,
    ) -> anyhow::Result<Self> {
        let (pool, home) = (&fixture.pool, &fixture.homes.home);
        let stop = handles.stop.clone();
        let end = Arc::new(HeldEnd {
            services: end_services(&handles),
            permits: Arc::clone(handles.transcripts.permits()),
            hold,
            reached: Notify::new(),
            steps: Mutex::default(),
        });
        let deliveries = Arc::new(Deliveries::default());
        let overrides = Arc::new(EndOverride {
            end: Arc::clone(&end),
            processor,
        });
        let door = Arc::new(hook_door(fixture, handles, Some(overrides), &deliveries)?);
        let slot = ExecutionSlot::default();
        let _ = slot.set(Arc::downgrade(&door));
        let replay = InboxReplay::new(
            Arc::clone(pool),
            Arc::new(SessionAdmission::default()),
            inbox(fixture),
            slot,
        );
        let dispatch = AdmittedDispatch::new(Arc::clone(pool), home.clone(), Arc::new(replay));
        let drain = HubInboxDrain::new(
            Arc::clone(pool),
            home.clone(),
            inbox(fixture),
            Arc::new(dispatch),
            Arc::new(HubReceiptAck::new(Arc::clone(pool))),
        );
        Ok(Self {
            end,
            stop,
            deliveries,
            drain,
            door,
        })
    }

    /// One recovery pass: how many hooks it settled and how many it left.
    async fn pass(&self) -> anyhow::Result<(u64, u64)> {
        let fields = self
            .drain
            .drain_once(HORIZON)
            .await
            .map_err(|error| anyhow::anyhow!("the drain pass failed: {error:?}"))?;
        Ok((fields.replayed, fields.residue_hook_count))
    }
}

fn inbox(fixture: &Fixture) -> PathBuf {
    fixture.homes.home.join("hooks/inbox")
}

/// The managed end as ghook queues it.
fn spool(fixture: &Fixture) -> anyhow::Result<PathBuf> {
    let inbox = inbox(fixture);
    std::fs::create_dir_all(&inbox)?;
    let path = inbox.join(format!("{ENVELOPE}.json"));
    let envelope = json!({
        "schema_version": 1,
        "enqueued_at": "2026-01-01T00:00:00Z",
        "source": "claude",
        "hook_type": "SessionEnd",
        "response_capability": "hook-response.v1",
        "headers": {"X-Gobby-Session-Id": SESSION},
        "input_data": {
            "session_id": "end-lane-live",
            "cwd": project_dir(fixture),
            "machine_id": HUB,
            "hook_event_name": "SessionEnd",
            "reason": "exit",
            "terminal_context": {"gobby_agent_run_id": RUN},
        },
    });
    std::fs::write(&path, envelope.to_string())?;
    Ok(path)
}

/// The session, run and task rows, as stored.
async fn rows(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT jsonb_build_object('session', to_jsonb(s), 'run', to_jsonb(r),
                 'task', to_jsonb(t))
             FROM sessions s JOIN agent_runs r ON r.child_session_id = s.id, tasks t
             WHERE s.id = $1",
            SESSION,
        )
        .await
}

/// A pane the host no longer has.
struct GonePane;

impl RunTerminal for GonePane {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(false)) })
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(None)) })
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(StopOutcome::Cancelled)) })
    }
}

/// The daemon's own sweep ports over a host that has no pane.
struct GonePanes(Arc<SweepHost>);

impl UnhealthyPorts for GonePanes {
    fn terminal(&self, _: Uuid, _: Uuid) -> Box<dyn RunTerminal + '_> {
        Box::new(GonePane)
    }

    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        self.0.ports.dead_terminal(run_id, unsettled)
    }
}

/// One pass of the native unhealthy-run sweep, which finds the fixture's pane gone. Answers the
/// runs it ended.
async fn sweep(fixture: &Fixture) -> anyhow::Result<Vec<Uuid>> {
    let mut extensions = Extensions::new();
    extensions.insert(handles(Arc::clone(&fixture.pool), &fixture.homes));
    extensions.insert::<Arc<dyn CompletionDelivery>>(Arc::new(Deliveries::default()));
    unhealthy_ports::install(&mut extensions);
    let host = extensions.get::<SweepHost>().context("the sweep's host")?;
    let sessions = host.sessions.clone();
    let pass = UnhealthySweep::default()
        .pass(&Sweep {
            pool: &fixture.pool,
            sessions,
            machine_id: uuid(HUB),
            ports: &GonePanes(host),
            processes: &SystemProcesses,
            held_terminals: &[],
            checked_terminals: &[uuid(PANE)],
        })
        .await
        .map_err(|error| anyhow::anyhow!("the sweep read no runs: {error:?}"))?;
    anyhow::ensure!(pass.failed.is_empty(), "failed checks: {:?}", pass.failed);
    Ok(pass.ended)
}

/// The reason of each quarantined hook.
fn quarantined(fixture: &Fixture) -> anyhow::Result<Vec<Value>> {
    let mut reasons = Vec::new();
    for entry in std::fs::read_dir(inbox(fixture).join("quarantine"))? {
        let path = entry?.path();
        if path.to_string_lossy().ends_with(".meta.json") {
            let meta: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            reasons.push(meta["reason"].clone());
        }
    }
    Ok(reasons)
}

const PLAN_LABEL: &str = "interactive:planning-in-progress:";

async fn seed_queued_run(fixture: &Fixture) -> anyhow::Result<PathBuf> {
    seed_dead_run(fixture).await?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}'"
        ))
        .await?;
    fixture
        .seed_task(json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]))
        .await?;
    spool(fixture)
}

async fn cut_after_commit(fixture: &Fixture) -> anyhow::Result<(Value, (u64, u64))> {
    let first = Lifetime::new(fixture, Some(Hold::AfterCommit))?;
    let (pass, snapshot) = tokio::join!(first.pass(), async {
        tokio::time::timeout(PROMPT, first.end.reached.notified())
            .await
            .context("the end never reached its first post-commit effect")?;
        let snapshot = rows(fixture).await;
        first.stop.settle_ends(None).await;
        snapshot
    });
    Ok((snapshot?, pass?))
}

#[test]
fn a_cut_while_preparing_the_verdict_commits_no_part_of_the_end() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let first = Lifetime::new(&fixture, Some(Hold::Decision))?;
        let (pass, before_commit) = tokio::join!(first.pass(), async {
            tokio::time::timeout(PROMPT, first.end.reached.notified())
                .await
                .context("the queued end never prepared its verdict")?;
            let snapshot = rows(&fixture).await;
            first.stop.settle_ends(None).await;
            snapshot
        });
        assert_eq!(pass?, (0, 1));
        let before_commit = before_commit?;
        assert_eq!(before_commit["session"]["status"], "active");
        assert_eq!(before_commit["run"]["status"], "running");
        assert_eq!(before_commit["session"]["pending_session_end"], Value::Null);
        assert!(queued.exists());
        assert_eq!(rows(&fixture).await?, before_commit);
        Ok(())
    })
}

#[test]
fn a_run_settlement_error_rolls_back_expiry_and_retries_the_delivery() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        fixture
            .sql(&format!(
                "CREATE FUNCTION reject_run_settlement() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'test settlement refusal'; END; $$;
                 CREATE TRIGGER reject_run_settlement BEFORE UPDATE OF status ON agent_runs
                 FOR EACH ROW WHEN (OLD.id = '{RUN}' AND NEW.status IS DISTINCT FROM OLD.status)
                 EXECUTE FUNCTION reject_run_settlement()"
            ))
            .await?;

        let first = Lifetime::new(&fixture, None)?;
        assert_eq!(
            first.pass().await?,
            (0, 1),
            "the failed settlement stays queued"
        );
        let failed = rows(&fixture).await?;
        assert_eq!(failed["session"]["status"], "active");
        assert_eq!(failed["run"]["status"], "running");
        assert_eq!(failed["session"]["pending_session_end"], Value::Null);
        assert!(queued.exists());
        assert!(first.deliveries.runs().is_empty());

        fixture
            .sql("DROP TRIGGER reject_run_settlement ON agent_runs")
            .await?;
        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        let committed = rows(&fixture).await?;
        assert_eq!(committed["session"]["status"], "expired");
        assert_eq!(committed["run"]["status"], "success");
        assert_eq!(committed["session"]["pending_session_end"], Value::Null);
        assert!(!queued.exists());
        assert_eq!(retry.deliveries.runs(), [uuid(RUN)]);
        Ok(())
    })
}

#[test]
fn the_drain_finishes_an_end_even_if_its_spool_file_disappears() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        fixture.seed_steps().await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        std::fs::remove_file(&queued)?;

        let next = Lifetime::new(&fixture, None)?;
        next.pass().await?;
        let settled = rows(&fixture).await?;
        assert_eq!(settled["run"], cut["run"]);
        assert_eq!(settled["run"]["status"], "success");
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(fixture.steps(SESSION).await?, 0);
        Ok(())
    })
}

#[test]
fn an_end_without_a_run_still_recovers_session_releases() -> anyhow::Result<()> {
    run(async |fixture| {
        std::fs::write(fixture.homes.home.join("machine_id"), HUB)?;
        fixture
            .seed_task(json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]))
            .await?;
        fixture.seed_steps().await?;
        let queued = spool(&fixture)?;
        let mut envelope: Value = serde_json::from_slice(&std::fs::read(&queued)?)?;
        envelope["input_data"]
            .as_object_mut()
            .context("hook object")?
            .remove("terminal_context");
        std::fs::write(&queued, serde_json::to_vec(&envelope)?)?;

        let first = Lifetime::new(&fixture, Some(Hold::AfterCommit))?;
        let (pass, cut) = tokio::join!(first.pass(), async {
            tokio::time::timeout(PROMPT, first.end.reached.notified())
                .await
                .context("the no-run end never reached its first post-commit effect")?;
            let cut = fixture
                .json("SELECT to_jsonb(s) FROM sessions s WHERE id = $1", SESSION)
                .await;
            first.stop.settle_ends(None).await;
            cut
        });
        assert_eq!(pass?, (0, 1));
        let cut = cut?;
        assert_eq!(cut["status"], "expired");
        assert_eq!(cut["pending_session_end"]["spool_key"], ENVELOPE);
        assert_eq!(cut["pending_session_end"]["run_id"], Value::Null);
        assert_eq!(cut["pending_session_end"]["attempt"], Value::Null);

        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        assert!(!queued.exists());
        let settled = fixture
            .json("SELECT to_jsonb(s) FROM sessions s WHERE id = $1", SESSION)
            .await?;
        assert_eq!(settled["pending_session_end"], Value::Null);
        assert_eq!(fixture.steps(SESSION).await?, 0);
        Ok(())
    })
}

#[test]
fn a_refused_release_keeps_the_mark_and_the_delivery() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        fixture.seed_steps().await?;

        let failed = Lifetime::new(&fixture, Some(Hold::RejectCleanup))?;
        assert_eq!(failed.pass().await?, (0, 1));
        assert!(queued.exists());
        let committed = rows(&fixture).await?;
        assert_eq!(committed["run"]["status"], "success");
        assert_eq!(
            committed["session"]["pending_session_end"]["spool_key"],
            ENVELOPE
        );
        assert_eq!(
            committed["task"]["labels"],
            json!([format!("{PLAN_LABEL}{SESSION}"), "retained"])
        );

        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        assert!(!queued.exists());
        let settled = rows(&fixture).await?;
        assert_eq!(settled["run"], committed["run"]);
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        Ok(())
    })
}

#[test]
fn a_resume_and_later_expiry_do_not_authorize_the_previous_delivery() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        assert_eq!(cut["session"]["pending_session_end"]["spool_key"], ENVELOPE);
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'active' WHERE id = '{SESSION}';
                 UPDATE sessions SET status = 'expired' WHERE id = '{SESSION}'"
            ))
            .await?;
        fixture.seed_steps().await?;
        let restarted = rows(&fixture).await?;
        assert_eq!(restarted["session"]["pending_session_end"], Value::Null);

        let next = Lifetime::new(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        assert_eq!(rows(&fixture).await?, restarted);
        assert_eq!(fixture.steps(SESSION).await?, 1);
        assert!(next.deliveries.runs().is_empty());
        Ok(())
    })
}

#[test]
fn a_reused_run_id_does_not_authorize_the_old_attempt() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        cut_after_commit(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'running', started_at = now(),
                 completed_at = NULL WHERE id = '{RUN}'"
            ))
            .await?;
        fixture.seed_steps().await?;
        let newer = rows(&fixture).await?;

        let next = Lifetime::new(&fixture, None)?;
        next.pass().await?;
        let checked = rows(&fixture).await?;
        assert_eq!(checked["run"], newer["run"]);
        assert_eq!(checked["task"], newer["task"]);
        assert_eq!(fixture.steps(SESSION).await?, 1);
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        assert!(next.deliveries.runs().is_empty());
        Ok(())
    })
}

#[test]
fn a_changed_run_owner_invalidates_only_the_old_end() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        assert_eq!(cut["session"]["pending_session_end"]["spool_key"], ENVELOPE);
        let newer_run = Uuid::new_v4();
        fixture
            .sql(&format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
                 VALUES ('{newer_run}', '{HUB}', '{OTHER}', 'claude', '', 'running');
                 UPDATE sessions SET agent_run_id = '{newer_run}' WHERE id = '{SESSION}'"
            ))
            .await?;
        fixture.seed_steps().await?;
        let owner = rows(&fixture).await?;
        assert_eq!(owner["session"]["pending_session_end"], Value::Null);
        let next = Lifetime::new(&fixture, None)?;
        next.pass().await?;
        assert_eq!(rows(&fixture).await?, owner);
        assert_eq!(fixture.steps(SESSION).await?, 1);
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        Ok(())
    })
}

#[test]
fn concurrent_drains_do_not_finish_one_end_twice() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        let a = Lifetime::new(&fixture, None)?;
        let b = Lifetime::new(&fixture, None)?;
        let (left, right) = tokio::join!(a.pass(), b.pass());
        left?;
        right?;
        let settled = rows(&fixture).await?;
        assert_eq!(settled["run"], cut["run"]);
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert!(!queued.exists());
        assert_eq!(
            a.end.count("ReleasePlanningLocks") + b.end.count("ReleasePlanningLocks"),
            1
        );
        assert!(a.deliveries.runs().len() + b.deliveries.runs().len() <= 1);
        Ok(())
    })
}

#[test]
fn an_http_end_cannot_recover_a_pending_inbox_end() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        assert_eq!(cut["session"]["pending_session_end"]["spool_key"], ENVELOPE);
        let attempts = Lifetime::new(&fixture, None)?;
        for key in ["n-1767225600001-unrelated", ENVELOPE] {
            let (_, mut live) = hook_delivery(
                &fixture,
                handles(Arc::clone(&fixture.pool), &fixture.homes),
                None,
                &attempts.deliveries,
            )?;
            live.admitted_header = Some(key.into());
            let _ = attempts.door.execute(live).await;
            assert_eq!(
                rows(&fixture).await?,
                cut,
                "live delivery {key} changed the end"
            );
            assert!(queued.exists());
        }

        assert_eq!(attempts.end.count("ReleasePlanningLocks"), 0);
        attempts.pass().await?;
        assert_eq!(attempts.end.count("ReleasePlanningLocks"), 1);
        assert!(!queued.exists());
        Ok(())
    })
}

#[test]
fn an_existing_termination_intent_keeps_its_outcome_and_the_end_owes_cleanup() -> anyhow::Result<()>
{
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET pending_terminal_action = 'fail',
                 pending_terminal_reason = 'health sweep won', termination_requested_at = now()
                 WHERE id = '{RUN}' AND status IN ('running', 'pending')"
            ))
            .await?;

        let pending = Lifetime::new(&fixture, None)?;
        assert_eq!(pending.pass().await?, (0, 1));
        let held = rows(&fixture).await?;
        assert_eq!(held["session"]["status"], "expired");
        assert_eq!(
            held["session"]["pending_session_end"]["spool_key"],
            ENVELOPE
        );
        assert_eq!(held["run"]["status"], "running");
        assert_eq!(held["run"]["pending_terminal_action"], "fail");
        assert!(queued.exists());

        fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'error', error = 'health sweep won',
                 pending_terminal_action = NULL, pending_terminal_reason = NULL,
                 termination_requested_at = NULL, completed_at = now() WHERE id = '{RUN}'"
            ))
            .await?;
        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        let settled = rows(&fixture).await?;
        assert_eq!(settled["run"]["status"], "error");
        assert_eq!(settled["run"]["error"], "health sweep won");
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert!(!queued.exists());
        Ok(())
    })
}

#[test]
fn transcript_archival_does_not_clear_the_pending_end() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET transcript_processed = true, updated_at = now()
                 WHERE id = '{SESSION}'"
            ))
            .await?;
        let processed = rows(&fixture).await?;
        assert_eq!(processed["session"]["transcript_processed"], true);
        assert_eq!(
            processed["session"]["pending_session_end"],
            cut["session"]["pending_session_end"]
        );
        assert_eq!(
            processed["session"]["pending_session_end"]["spool_key"],
            ENVELOPE
        );
        assert!(queued.exists());
        Ok(())
    })
}

#[test]
fn a_sweep_and_a_drain_leave_the_releases_to_the_live_end_until_it_stops() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let lifetime = Lifetime::new(&fixture, Some(Hold::AfterCommit))?;
        let (_, mut live) = hook_delivery(
            &fixture,
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            None,
            &lifetime.deliveries,
        )?;
        live.admitted_header = Some(ENVELOPE.into());
        let during = async {
            tokio::time::timeout(PROMPT, lifetime.end.reached.notified())
                .await
                .context("the live end never reached its post-commit effect")?;
            let before = rows(&fixture).await?;
            let (sweep_a, sweep_b, drained) =
                tokio::join!(sweep(&fixture), sweep(&fixture), lifetime.pass());
            assert!(sweep_a?.is_empty());
            assert!(sweep_b?.is_empty());
            assert_eq!(drained?, (0, 1));
            assert!(queued.exists());
            assert_eq!(rows(&fixture).await?, before);
            assert_eq!(
                before["session"]["pending_session_end"]["spool_key"],
                ENVELOPE
            );
            assert_eq!(lifetime.end.count("ReleasePlanningLocks"), 0);
            anyhow::Ok(())
        };
        tokio::select! {
            result = during => result?,
            _ = lifetime.door.execute(live) => anyhow::bail!("the held live end returned first"),
        }

        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(retry.end.count("ReleasePlanningLocks"), 1);
        Ok(())
    })
}

/// A cut after the run and session commit leaves only the owned releases for the next drain.
#[test]
fn an_end_cut_after_commit_replays_the_owed_releases() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        fixture.seed_pane().await?;
        fixture.seed_steps().await?;
        fixture
            .seed_variables(json!({EPIC: "/end-lane/epic"}))
            .await?;
        fixture
            .sql(&format!(
                "UPDATE terminals SET agent_run_id = '{RUN}' WHERE id = '{PANE}';
                 UPDATE agent_runs SET provider = 'claude', terminal_id = '{PANE}'
                 WHERE id = '{RUN}';
                 INSERT INTO task_dispatch_mutex
                     (task_id, lease_until, lease_holder, run_id, action_kind)
                 VALUES ('{TASK}', now() + interval '10 minutes', 'end-lane', '{RUN}', 'spawn')"
            ))
            .await?;
        let (cut, pass) = cut_after_commit(&fixture).await?;
        assert_eq!(cut["session"]["status"], "expired");
        assert_eq!(cut["run"]["status"], "success", "same commit as expiry");
        assert_eq!(cut["session"]["pending_session_end"]["spool_key"], ENVELOPE);
        assert_eq!(pass, (0, 1), "a cut end stays queued");
        assert!(queued.exists());
        assert_eq!(rows(&fixture).await?, cut, "a cut end writes nothing more");
        let late_intent = fixture
            .json(
                "WITH claimed AS (
                     UPDATE agent_runs SET pending_terminal_action = 'fail'
                     WHERE id = $1 AND status IN ('pending', 'running') RETURNING id
                 ) SELECT to_jsonb(count(*)) FROM claimed",
                RUN,
            )
            .await?;
        assert_eq!(
            late_intent, 0,
            "a stale health read cannot claim the committed run"
        );

        let next = Lifetime::new(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0), "the next drain settles it");
        assert!(!queued.exists());
        assert!(quarantined(&fixture)?.is_empty());
        let settled = rows(&fixture).await?;
        assert_eq!(settled["run"], cut["run"], "the run is settled only once");
        assert_eq!(settled["session"]["status"], "expired");
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(fixture.pane().await?, json!(["exited", SESSION]));
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert_eq!(fixture.steps(SESSION).await?, 0);
        assert_eq!(fixture.variables().await?[EPIC], Value::Null);
        let lease = fixture
            .json(
                "SELECT to_jsonb(count(*)) FROM task_dispatch_mutex WHERE task_id = $1",
                TASK,
            )
            .await?;
        assert_eq!(lease, 0);
        assert!(sweep(&fixture).await?.is_empty());
        Ok(())
    })
}

/// An end cut before its status write leaves its session live, so the replay fence admits it.
#[test]
fn an_end_cut_before_its_status_write_is_replayed_once_by_the_next_drain() -> anyhow::Result<()> {
    // The drain runs on worker threads. Its warnings say why a pass leaves the end queued.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}'"
            ))
            .await?;
        let label = format!("interactive:planning-in-progress:{SESSION}");
        fixture.seed_task(json!([label, "retained"])).await?;
        let queued = spool(&fixture)?;

        let first = Lifetime::new(&fixture, Some(Hold::FirstStep))?;
        let (pass, held) = tokio::join!(first.pass(), async {
            tokio::time::timeout(PROMPT, first.end.reached.notified())
                .await
                .context("the end never reached its first step")?;
            let held = rows(&fixture).await?;
            first.stop.settle_ends(None).await;
            anyhow::Ok(held)
        });
        let held = held?;
        assert_eq!(held["session"]["status"], "active", "held before the write");
        assert_eq!(pass?, (0, 1), "a cut end stays queued");
        assert!(queued.exists());
        assert_eq!(rows(&fixture).await?, held, "a cut end writes nothing");
        assert_eq!(first.deliveries.runs(), Vec::<Uuid>::new());
        assert_eq!(first.end.count(""), 1, "no step follows the cut");

        let next = Lifetime::new(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0), "the next drain settles it");
        assert!(!queued.exists());
        let settled = rows(&fixture).await?;
        assert_eq!(settled["session"]["status"], "expired");
        assert_eq!(settled["run"]["status"], "success");
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert_eq!(next.deliveries.runs(), [uuid(RUN)]);
        for step in ["EnqueueAutoLink", "DispatchSummary"] {
            assert_eq!(next.end.count(step), 1, "{step}");
        }

        // The same envelope queued again is known as processed.
        let steps = next.end.count("");
        spool(&fixture)?;
        assert_eq!(next.pass().await?, (0, 0));
        assert!(!queued.exists());
        assert_eq!(rows(&fixture).await?, settled);
        assert_eq!(next.deliveries.runs(), [uuid(RUN)]);
        assert_eq!(next.end.count(""), steps, "no step runs twice");
        Ok(())
    })
}
