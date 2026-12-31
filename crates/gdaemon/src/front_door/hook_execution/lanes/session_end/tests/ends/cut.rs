//! r11: what the next lifetime's inbox drain does with a queued session end that a stop cut. Each
//! lifetime has its own door, stop control and drain over the one spool and database.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::unhealthy::process::SystemProcesses;
use gobby_agents::unhealthy::{DeadTerminal, Sweep, UnhealthyPorts, UnhealthySweep};
use gobby_core::family::Extensions;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableMutation;
use gobby_ingress::SessionAdmission;
use gobby_ingress::adapter_execution::AdapterExecution;
use gobby_ingress::seams::HandlerError;
use tokio::sync::{Notify, Semaphore};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::super::super::end_services;
use super::sweep::{
    Deliveries, hook_delivery, hook_door_with_extensions, project_dir, seed_dead_run,
};
use super::*;
use crate::front_door::hook_execution::HookExecution;
use crate::front_door::hook_execution::lanes::{LaneHandles, LaneOverrides};
use crate::front_door::hook_execution::replay::{ExecutionSlot, InboxReplay};
use crate::hook_flip_lifecycle::AdmittedDispatch;
use crate::hook_handlers::composer::end_ports::{
    EndDecision, EndDecisionError, EndRun, EndServices,
};
use crate::hook_handlers::session_end::SessionEndTerminal;
use crate::hook_inbox_drain::HubInboxDrain;
use crate::hook_receipt_ack::HubReceiptAck;
use crate::lifecycle::ownership::ProcessorOwner;
use crate::lifecycle::stop::control::StopControl;
#[cfg(unix)]
use crate::lifecycle::worker_exchange::ExchangeDriver;
#[cfg(unix)]
use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession};
#[cfg(unix)]
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker};
#[cfg(unix)]
use crate::lifecycle::worker_ops::{StopFlag, WorkerOpClient, WorkerOps};
use crate::periodic::unhealthy_agents::SweepHost;
use crate::startup::progress::StartupProgress;
use crate::unhealthy_ports;

mod held_run;
mod monitor_steps;
mod prompt_steps;
mod run_cleanup;
#[cfg(unix)]
mod snapshot;
mod stop_join;
mod waits;

const ENVELOPE: &str = "n-1767225600000-cut-end";
/// Later than the envelope's own time, so a recovery pass takes it.
const HORIZON: i64 = 1_767_225_660_000;
/// A hang guard, far above what any step here takes.
const PROMPT: Duration = Duration::from_secs(10);
/// How long a replay may take where its time is not under test, so a loaded host does not cut an
/// end the row expects to settle. `waits` tests the product's `BARRIER_BUDGET`.
const REPLAY_GUARD: Duration = Duration::from_secs(60);

/// Where a held end stops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// In its first step, before the status write.
    FirstStep,
    /// While the transcript verdict is still being prepared.
    Decision,
    /// Once the verdict has been computed, before the caller can use it.
    VerdictReady,
    /// Before the planning-label query, until the lock observer is ready.
    BeforePlanningLock,
    /// Between releasing the epic workspace and deleting session steps.
    BeforeStepCleanup,
    /// Before releasing an unmanaged pane, until the concurrent bind holds its session.
    BeforeTerminalRelease,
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
    proceed: Notify,
    steps: Mutex<Vec<String>>,
    #[cfg(unix)]
    decisions_started: AtomicUsize,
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
            if matches!(&step, SessionEndStep::DeleteStepInstances)
                && self.hold == Some(Hold::BeforeStepCleanup)
            {
                self.reached.notify_one();
                self.proceed.notified().await;
            }
            if matches!(&step, SessionEndStep::ReleaseTerminal { .. })
                && self.hold == Some(Hold::BeforeTerminalRelease)
            {
                self.reached.notify_one();
                self.proceed.notified().await;
            }
            if matches!(&step, SessionEndStep::ReleasePlanningLocks) {
                match self.hold {
                    Some(Hold::BeforePlanningLock) => {
                        self.reached.notify_one();
                        self.proceed.notified().await;
                    }
                    Some(Hold::RejectCleanup) => {
                        return Err(HandlerError::SeamUnavailable {
                            message: "test planning release refused".into(),
                        });
                    }
                    _ => {}
                }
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
    ) -> BoxFut<'a, Result<EndDecision, EndDecisionError>> {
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
            #[cfg(unix)]
            self.decisions_started.fetch_add(1, Ordering::Relaxed);
            let decision = self
                .services
                .decision(owner, run_id, attested_turns)
                .await?;
            if self.hold == Some(Hold::VerdictReady) {
                self.reached.notify_one();
                self.proceed.notified().await;
            }
            Ok(decision)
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
    #[cfg(unix)]
    replay_worker: Option<ReplayWorker>,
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
        let extensions = Extensions::new();
        Self::over_extensions(fixture, hold, handles, processor, extensions, REPLAY_GUARD)
    }

    fn over_extensions(
        fixture: &Fixture,
        hold: Option<Hold>,
        handles: LaneHandles,
        processor: Option<Arc<Processor>>,
        extensions: Extensions,
        budget: Duration,
    ) -> anyhow::Result<Self> {
        let (pool, home) = (&fixture.pool, &fixture.homes.home);
        let stop = handles.stop.clone();
        let end = Arc::new(HeldEnd {
            services: end_services(&handles),
            permits: Arc::clone(handles.transcripts.permits()),
            hold,
            reached: Notify::new(),
            proceed: Notify::new(),
            steps: Mutex::default(),
            #[cfg(unix)]
            decisions_started: AtomicUsize::new(0),
        });
        let deliveries = Arc::new(Deliveries::default());
        let overrides = Arc::new(EndOverride {
            end: Arc::clone(&end),
            processor,
        });
        let door = Arc::new(hook_door_with_extensions(
            fixture,
            handles,
            Some(overrides),
            &deliveries,
            extensions,
        )?);
        let slot = ExecutionSlot::default();
        let _ = slot.set(Arc::downgrade(&door));
        let replay = InboxReplay::new(
            Arc::clone(pool),
            Arc::new(SessionAdmission::default()),
            inbox(fixture),
            slot,
            budget,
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
            #[cfg(unix)]
            replay_worker: None,
        })
    }

    /// One recovery pass: how many hooks it settled and how many it left.
    async fn pass(&self) -> anyhow::Result<(u64, u64)> {
        let pass = self.drain.drain_once(HORIZON);
        #[cfg(unix)]
        let pass = self.answer_spawn_checks(pass);
        let fields = pass
            .await
            .map_err(|error| anyhow::anyhow!("the drain pass failed: {error:?}"))?;
        Ok((fields.replayed, fields.residue_hook_count))
    }

    #[cfg(unix)]
    async fn answer_spawn_checks<T>(&self, pass: impl Future<Output = T>) -> T {
        let Some(worker) = &self.replay_worker else {
            return pass.await;
        };
        let mut peer = worker.peer.lock().await;
        let before = self.end.decisions_started.load(Ordering::Relaxed);
        let mut requests = 0;
        tokio::pin!(pass);
        let result = loop {
            tokio::select! {
                biased;
                () = answer_replay_worker(&mut peer) => requests += 1,
                result = &mut pass => break result,
            }
        };
        let decisions = self.end.decisions_started.load(Ordering::Relaxed) - before;
        assert_eq!(
            requests, decisions,
            "spawn checks for the admitted replay decisions"
        );
        result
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

fn spool_unmanaged(fixture: &Fixture) -> anyhow::Result<PathBuf> {
    std::fs::write(fixture.homes.home.join("machine_id"), HUB)?;
    let queued = spool(fixture)?;
    let mut envelope: Value = serde_json::from_slice(&std::fs::read(&queued)?)?;
    envelope["input_data"]
        .as_object_mut()
        .context("hook object")?
        .remove("terminal_context");
    std::fs::write(&queued, serde_json::to_vec(&envelope)?)?;
    Ok(queued)
}

async fn stored_session(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json("SELECT to_jsonb(s) FROM sessions s WHERE id = $1", SESSION)
        .await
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

#[derive(Clone, Copy)]
enum Presence {
    Absent,
    Live,
    LiveAfterFirstProbe,
    Unknown,
}

/// A pane whose visibility is controlled by the fixture.
struct SweepPane<'a> {
    presence: Presence,
    probes: &'a AtomicUsize,
}

impl RunTerminal for SweepPane<'_> {
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move {
            assert_eq!(bound.map(|attempt| attempt.terminal_id), Some(uuid(PANE)));
            let probe = self.probes.fetch_add(1, Ordering::SeqCst);
            match self.presence {
                Presence::Absent => Ok(Held::Attempt(false)),
                Presence::Live => Ok(Held::Attempt(true)),
                Presence::LiveAfterFirstProbe => Ok(Held::Attempt(probe > 0)),
                Presence::Unknown => Err(EffectFailure {
                    code: "presence_unproven".into(),
                    stage: None,
                }),
            }
        })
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

/// The daemon's own sweep ports with a fixture-controlled pane.
struct SweepPanes {
    host: Option<Arc<SweepHost>>,
    presence: Presence,
    probes: AtomicUsize,
}

impl UnhealthyPorts for SweepPanes {
    fn prepare_session_retirement(
        &self,
        session_id: Uuid,
    ) -> Option<Box<dyn FnOnce() + Send + '_>> {
        self.host
            .as_ref()?
            .ports
            .prepare_session_retirement(session_id)
    }

    fn terminal(&self, run: Uuid, terminal: Uuid) -> Box<dyn RunTerminal + '_> {
        assert_eq!((run, terminal), (uuid(RUN), uuid(PANE)));
        Box::new(SweepPane {
            presence: self.presence,
            probes: &self.probes,
        })
    }

    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        self.host
            .as_ref()
            .expect("inbox admission only probes presence")
            .ports
            .dead_terminal(run_id, unsettled)
    }
}

/// One pass of the native unhealthy-run sweep, which finds the fixture's pane gone. Answers the
/// runs it ended.
async fn sweep(fixture: &Fixture) -> anyhow::Result<Vec<Uuid>> {
    sweep_with_pane(fixture, false, Arc::new(Deliveries::default())).await
}

async fn sweep_with_pane(
    fixture: &Fixture,
    present: bool,
    deliveries: Arc<Deliveries>,
) -> anyhow::Result<Vec<Uuid>> {
    let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
    sweep_over(fixture, present, deliveries, handles, None).await
}

async fn sweep_over(
    fixture: &Fixture,
    present: bool,
    deliveries: Arc<Deliveries>,
    handles: LaneHandles,
    processor: Option<Arc<Processor>>,
) -> anyhow::Result<Vec<Uuid>> {
    let mut extensions = Extensions::new();
    extensions.insert(handles);
    extensions.insert::<Arc<dyn CompletionDelivery>>(deliveries);
    if let Some(processor) = processor {
        extensions.insert(ProcessorOwner::Native(processor));
    }
    unhealthy_ports::install(&mut extensions);
    let host = extensions.get::<SweepHost>().context("the sweep's host")?;
    let sessions = host.sessions.clone();
    let panes = SweepPanes {
        host: Some(host),
        presence: if present {
            Presence::Live
        } else {
            Presence::Absent
        },
        probes: AtomicUsize::new(0),
    };
    let pass = UnhealthySweep::default()
        .pass(&Sweep {
            pool: &fixture.pool,
            sessions,
            machine_id: uuid(HUB),
            ports: &panes,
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
    let entries = match std::fs::read_dir(inbox(fixture).join("quarantine")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut reasons = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.to_string_lossy().ends_with(".meta.json") {
            let meta: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            reasons.push(meta["reason"].clone());
        }
    }
    Ok(reasons)
}

const PLAN_LABEL: &str = "interactive:planning-in-progress:";
#[cfg(unix)]
const ORIGINAL_RUN: &str = "5e5d0000-0000-4000-8000-000000000009";

async fn seed_queued_run(fixture: &Fixture) -> anyhow::Result<PathBuf> {
    seed_dead_run(fixture).await?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET provider = 'claude', started_at = '2025-12-31T23:55:00Z'
             WHERE id = '{RUN}'"
        ))
        .await?;
    fixture
        .seed_task(json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]))
        .await?;
    spool(fixture)
}

/// Seed the ordinary terminal metadata that preparation would backfill before the end lane.
async fn seed_replay_context(fixture: &Fixture, queued: &Path) -> anyhow::Result<Value> {
    let envelope: Value = serde_json::from_slice(&std::fs::read(queued)?)?;
    let input = &envelope["input_data"];
    let mut context = input["terminal_context"].clone();
    context["cwd"] = input["cwd"].clone();
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
            &[&uuid(SESSION), &context],
        )
        .await?;
    Ok(envelope)
}

async fn seed_completed_step(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "INSERT INTO agent_step_instances
                 (id, session_id, agent_name, current_step, snapshot_json, variables)
             VALUES (gen_random_uuid(), '{SESSION}', 'end-lane-fixture', 'finish',
                  '{{\"steps\":[{{\"name\":\"finish\"}}]}}'::jsonb,
                  '{{\"step_workflow_complete\":true}}'::jsonb)"
        ))
        .await
}

async fn seed_completed_step_with_other(fixture: &Fixture) -> anyhow::Result<()> {
    seed_completed_step(fixture).await?;
    fixture
        .sql(&format!(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), '{OTHER}', 'end-lane-fixture', '{{}}'::jsonb)"
        ))
        .await
}

fn assert_only_spawn_lease_released(committed: &Value, settled: &Value) -> anyhow::Result<()> {
    assert_eq!(committed["resume_metadata_json"], Value::Null);
    let marker = json!({"spawn_lease_run_id": null});
    assert_eq!(settled["resume_metadata_json"], marker);
    let committed_at = chrono::DateTime::parse_from_rfc3339(
        committed["updated_at"]
            .as_str()
            .context("committed run timestamp")?,
    )?;
    let settled_at = chrono::DateTime::parse_from_rfc3339(
        settled["updated_at"]
            .as_str()
            .context("settled run timestamp")?,
    )?;
    assert!(settled_at > committed_at);
    let mut expected = committed.clone();
    expected["resume_metadata_json"] = marker;
    expected["updated_at"] = settled["updated_at"].clone();
    assert_eq!(
        *settled, expected,
        "only spawn-lease cleanup rewrites the run"
    );
    Ok(())
}

async fn cut_after_commit(fixture: &Fixture) -> anyhow::Result<(Value, (u64, u64))> {
    let first = dead_replay(fixture, Some(Hold::AfterCommit))?;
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
        bind_replay_pane(&fixture).await?;
        let first = dead_replay(&fixture, Some(Hold::Decision))?;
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
        bind_replay_pane(&fixture).await?;
        fixture
            .sql(&format!(
                "BEGIN;
                 SET LOCAL ROLE NONE;
                 CREATE FUNCTION reject_run_settlement() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'test settlement refusal'; END; $$;
                 CREATE TRIGGER reject_run_settlement BEFORE UPDATE OF status ON agent_runs
                 FOR EACH ROW WHEN (OLD.id = '{RUN}' AND NEW.status IS DISTINCT FROM OLD.status)
                 EXECUTE FUNCTION reject_run_settlement();
                 COMMIT"
            ))
            .await?;
        let refused = fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"
            ))
            .await
            .expect_err("the settlement trigger refuses the lane's role");
        assert_eq!(
            refused
                .downcast_ref::<tokio_postgres::Error>()
                .and_then(tokio_postgres::Error::as_db_error)
                .map(tokio_postgres::error::DbError::message),
            Some("test settlement refusal")
        );

        let first = dead_replay(&fixture, None)?;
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
            .sql("BEGIN; SET LOCAL ROLE NONE; DROP TRIGGER reject_run_settlement ON agent_runs; COMMIT")
            .await?;
        let retry = dead_replay(&fixture, None)?;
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
fn a_verdict_cannot_expire_the_session_of_a_new_run_attempt() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        let first = dead_replay(&fixture, Some(Hold::VerdictReady))?;
        let (pass, newer) = tokio::join!(first.pass(), async {
            tokio::time::timeout(PROMPT, first.end.reached.notified()).await?;
            fixture
                .sql(&format!(
                    "UPDATE agent_runs SET started_at = now() WHERE id = '{RUN}'"
                ))
                .await?;
            let newer = rows(&fixture).await;
            first.end.proceed.notify_one();
            newer
        });
        assert_eq!(pass?, (0, 1));
        let newer = newer?;
        assert_eq!(newer["session"]["status"], "active");
        assert_eq!(newer["run"]["status"], "running");
        assert_eq!(newer["session"]["pending_session_end"], Value::Null);
        assert_eq!(rows(&fixture).await?, newer);
        assert!(queued.exists());
        assert!(first.deliveries.runs().is_empty());
        Ok(())
    })
}

#[test]
fn losing_the_daemon_lease_after_the_verdict_keeps_the_unwritten_end_queued() -> anyhow::Result<()>
{
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        seed_replay_context(&fixture, &queued).await?;
        let prior = rows(&fixture).await?;
        let first = dead_replay(&fixture, Some(Hold::VerdictReady))?;
        let (pass, lost) = tokio::join!(first.pass(), async {
            tokio::time::timeout(PROMPT, first.end.reached.notified()).await?;
            fixture
                .sql("UPDATE deployment_runtime SET fencing_epoch = 2")
                .await?;
            fixture.pool.rebind_fence(WriteFence::new(FENCE, 2));
            first.end.proceed.notify_one();
            anyhow::Ok(())
        });
        lost?;
        assert!(
            pass.is_err() || pass? == (0, 1),
            "the old pass cannot settle the end"
        );
        assert!(queued.exists());
        let after = rows(&fixture).await?;
        for (row, fields) in prior.as_object().context("prior end rows")? {
            for (field, value) in fields.as_object().context("prior row fields")? {
                assert_eq!(&after[row][field], value, "{row}.{field} after lease loss");
            }
        }
        assert!(first.deliveries.runs().is_empty());
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn end_waits_on_a_claimed_planning_task_before_locking_the_session() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        let ((pass, observed), frames) = with_spawn_worker(&fixture, async |handles| {
            let progress = Arc::new(StartupProgress::new());
            progress.mark_recovery_ready();
            let first = with_terminal_proof(
                &fixture,
                handles,
                Presence::Absent,
                progress,
                Some(Hold::BeforePlanningLock),
            )?;
            Ok(tokio::join!(
                first.pass(),
                observe_end_lock_order(&fixture, &first, true)
            ))
        })
        .await?;
        assert!(
            !frames.is_empty(),
            "the run's spawn check reached the worker"
        );
        observed?;
        assert_eq!(pass?, (1, 0));
        assert!(!queued.exists());
        let final_rows = rows(&fixture).await?;
        assert_eq!(final_rows["task"]["labels"], json!(["retained"]));
        assert_eq!(final_rows["task"]["claimed_by_session_id"], SESSION);
        assert_eq!(final_rows["run"]["status"], "success");
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn end_waits_on_the_session_variable_key_before_locking_the_run() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        let ((pass, observed), frames) = with_spawn_worker(&fixture, async |handles| {
            let progress = Arc::new(StartupProgress::new());
            progress.mark_recovery_ready();
            let first = with_terminal_proof(
                &fixture,
                handles,
                Presence::Absent,
                progress,
                Some(Hold::VerdictReady),
            )?;
            Ok(tokio::join!(
                first.pass(),
                observe_end_lock_order(&fixture, &first, false)
            ))
        })
        .await?;
        assert_eq!(
            frames,
            [(
                "terminal_spawns_in_doubt".into(),
                json!({"terminal_ids": [PANE]})
            )]
        );
        assert_eq!(
            observed?, "advisory",
            "the end waited on session variable key 950"
        );
        assert_eq!(pass?, (1, 0));
        assert!(!queued.exists());
        let final_rows = rows(&fixture).await?;
        assert_eq!(final_rows["run"]["status"], "success");
        assert_eq!(final_rows["task"]["claimed_by_session_id"], SESSION);
        Ok(())
    })
}

#[cfg(unix)]
async fn with_spawn_worker<T>(
    fixture: &Fixture,
    check: impl AsyncFnOnce(LaneHandles) -> anyhow::Result<T>,
) -> anyhow::Result<(T, Vec<(String, Value)>)> {
    with_end_worker(fixture, 4, check, async |op, params| {
        assert_eq!(op, "terminal_spawns_in_doubt");
        assert_eq!(params, &json!({"terminal_ids": [PANE]}));
        Ok(Answer::Reply(json!([])))
    })
    .await
}

#[cfg(unix)]
async fn with_end_worker<T>(
    fixture: &Fixture,
    max_requests: usize,
    check: impl AsyncFnOnce(LaneHandles) -> anyhow::Result<T>,
    mut answer: impl AsyncFnMut(&str, &Value) -> anyhow::Result<Answer>,
) -> anyhow::Result<(T, Vec<(String, Value)>)> {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::{mpsc, watch};

    use crate::lifecycle::worker_channel::{WorkerLink, read_frame};

    let (link, mut peer) = WorkerLink::test_pair()?;
    let (retire, _retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(1).expect("the fixture worker generation is nonzero");
    let (driver, client) = ExchangeDriver::spawn(link, session, retire.clone());
    let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
    let mut handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
    handles.worker_ops = Arc::new(WorkerOps::new(watch::channel(Some(ops)).1));
    let operation = check(handles);
    tokio::pin!(operation);
    let mut frames = Vec::new();
    let result = loop {
        tokio::select! {
            result = &mut operation => break result?,
            request = read_frame(&mut peer, 64 * 1024) => {
                let request = request.map_err(|_| anyhow::anyhow!("read the end worker request"))?;
                let frame: Value = serde_json::from_slice(&request)?;
                let body = &frame["body"];
                let op = body["op"].as_str().context("end worker operation")?;
                let params = &body["params"];
                assert!(frames.len() < max_requests, "unexpected repeated worker requests: {frames:?}");
                let reply = answer(op, params).await?;
                let response = FakeWorker::answering([reply])
                    .exchange(&request, 64 * 1024)
                    .await
                    .map_err(|_| anyhow::anyhow!("answer the end worker request"))?;
                frames.push((op.to_owned(), params.clone()));
                peer.write_u32(u32::try_from(response.len())?).await?;
                peer.write_all(&response).await?;
            }
        }
    };
    Ok((result, frames))
}

async fn seed_end_with_claim(fixture: &Fixture) -> anyhow::Result<PathBuf> {
    let queued = seed_queued_run(fixture).await?;
    fixture.seed_pane().await?;
    fixture
        .sql(&format!(
            "UPDATE tasks SET claimed_by_session_id = '{SESSION}' WHERE id = '{TASK}';
         UPDATE agent_runs SET terminal_id = '{PANE}', task_id = '{TASK}' WHERE id = '{RUN}';
         UPDATE terminals SET agent_run_id = '{RUN}' WHERE id = '{PANE}'"
        ))
        .await?;
    Ok(queued)
}

#[cfg(unix)]
#[test]
fn an_end_waits_for_an_unavailable_terminal_spawn_check() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        let before = rows(&fixture).await?;
        let progress = Arc::new(StartupProgress::new());
        progress.mark_recovery_ready();
        let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        let drain = with_terminal_proof(
            &fixture,
            handles,
            Presence::Absent,
            Arc::clone(&progress),
            None,
        )?;
        let pass = drain.pass().await?;
        let after = rows(&fixture).await?;
        assert_eq!(
            (
                pass,
                queued.exists(),
                &after["session"]["status"],
                &after["run"],
                &after["task"],
                drain.deliveries.runs(),
            ),
            (
                (0, 1),
                true,
                &before["session"]["status"],
                &before["run"],
                &before["task"],
                Vec::<Uuid>::new(),
            )
        );
        assert_eq!(drain.end.count("EnqueueAutoLink"), 0);
        assert_eq!(drain.end.count("DispatchSummary"), 0);
        let (_, frames) = with_spawn_worker(&fixture, async |handles| {
            let drain = with_terminal_proof(&fixture, handles, Presence::Absent, progress, None)?;
            assert_managed_end_settled(&fixture, &drain).await?;
            assert!(!queued.exists());
            Ok(())
        })
        .await?;
        assert!(!frames.is_empty(), "the resumed check reached the worker");
        Ok(())
    })
}

async fn observe_end_lock_order(
    fixture: &Fixture,
    lifetime: &Lifetime,
    wait_on_task: bool,
) -> anyhow::Result<String> {
    tokio::time::timeout(PROMPT, lifetime.end.reached.notified())
        .await
        .context("end reached the fixture's pause")?;
    let (observer, connection) =
        tokio_postgres::connect(&fixture.database_url, tokio_postgres::NoTls).await?;
    let observe = fixture
        .pool
        .transaction(None, async |holder| {
            if wait_on_task {
                // The existing spawn-start task lock, held before its session-variable lock.
                holder
                    .query_one(
                        "SELECT id FROM tasks WHERE id = $1 FOR UPDATE",
                        &[&uuid(TASK)],
                    )
                    .await?;
            } else {
                holder
                    .acquire_lock(&SessionVariableMutation {
                        session_id: uuid(SESSION),
                    })
                    .await?;
                holder
                    .query_one(
                        "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
                        &[&uuid(SESSION)],
                    )
                    .await?;
            }
            let blocker_pid: i32 = holder
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .get(0);
            lifetime.end.proceed.notify_one();

            let observed = async {
                let wait = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if let Some(row) = observer
                            .query_opt(
                                "SELECT wait_event FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event IS NOT NULL
                           AND $1 = ANY(pg_blocking_pids(pid))",
                                &[&blocker_pid],
                            )
                            .await?
                        {
                            return Ok::<_, anyhow::Error>(row.get(0));
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await;
                let wait_event: String = match wait {
                    Ok(event) => event?,
                    Err(error) => {
                        let pool = fixture.pool.status();
                        let backends = observer
                            .query(
                                "SELECT pid, state, wait_event_type, wait_event, pg_blocking_pids(pid)
                                 FROM pg_stat_activity WHERE datname = current_database()
                                   AND pid <> pg_backend_pid() ORDER BY pid",
                                &[],
                            )
                            .await?
                            .into_iter()
                            .map(|row| {
                                (
                                    row.get::<_, i32>(0),
                                    row.get::<_, Option<String>>(1),
                                    row.get::<_, Option<String>>(2),
                                    row.get::<_, Option<String>>(3),
                                    row.get::<_, Vec<i32>>(4),
                                )
                            })
                            .collect::<Vec<_>>();
                        return Err(error).with_context(|| {
                            format!(
                                "end did not wait on holder {blocker_pid}; pool {pool:?}; \
                                 backends (pid, state, wait type, wait event, blockers) {backends:?}"
                            )
                        });
                    }
                };
                let rows = [
                    ("agent_runs", RUN),
                    ("terminals", PANE),
                    ("sessions", SESSION),
                ];
                let checks = if wait_on_task { &rows[..] } else { &rows[..2] };
                for (table, id) in checks {
                    if let Err(error) = observer
                        .query_one(
                            &format!("SELECT id FROM {table} WHERE id = $1 FOR UPDATE NOWAIT"),
                            &[&uuid(id)],
                        )
                        .await
                    {
                        anyhow::ensure!(
                            error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE),
                            "{error:?}"
                        );
                        anyhow::bail!(
                            "end locked {table} before the controlled lock (SQLSTATE 55P03)"
                        );
                    }
                }
                Ok(wait_event)
            }
            .await;
            Ok::<_, anyhow::Error>(observed)
        });
    tokio::select! {
        observed = observe => observed?,
        closed = connection => {
            closed.context("lock observer connection failed")?;
            anyhow::bail!("lock observer connection closed before the probe");
        }
    }
}

#[test]
fn the_drain_finishes_an_end_even_if_its_spool_file_disappears() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        seed_completed_step_with_other(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        std::fs::remove_file(&queued)?;

        let next = Lifetime::new(&fixture, None)?;
        next.pass().await?;
        let settled = rows(&fixture).await?;
        assert_only_spawn_lease_released(&cut["run"], &settled["run"])?;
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
        fixture
            .seed_task(json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]))
            .await?;
        fixture.seed_steps().await?;
        let queued = spool_unmanaged(&fixture)?;

        let cut = cut_unmanaged_end(&fixture).await?;
        assert_eq!(cut["status"], "expired");
        assert_eq!(cut["pending_session_end"]["spool_key"], ENVELOPE);
        assert_eq!(cut["pending_session_end"]["run_id"], Value::Null);
        assert_eq!(cut["pending_session_end"]["attempt"], Value::Null);

        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        assert!(!queued.exists());
        let settled = stored_session(&fixture).await?;
        assert_eq!(settled["pending_session_end"], Value::Null);
        assert_eq!(fixture.steps(SESSION).await?, 0);
        Ok(())
    })
}

#[test]
fn an_unmanaged_end_releases_its_pane_after_a_concurrent_bind() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        fixture.seed_pane().await?;
        let drain = Lifetime::new(&fixture, Some(Hold::BeforeTerminalRelease))?;
        let (observer, connection) =
            tokio_postgres::connect(&fixture.database_url, tokio_postgres::NoTls).await?;
        let bind = async {
            tokio::time::timeout(PROMPT, drain.end.reached.notified()).await?;
            fixture
                .pool
                .transaction(None, async |holder| {
                    let session = uuid(SESSION);
                    let terminal = uuid(PANE);
                    holder
                        .query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&session])
                        .await?;
                    let blocker: i32 = holder.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
                    drain.end.proceed.notify_one();
                    tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            if observer
                                .query_opt(
                                    "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                                     AND $1 = ANY(pg_blocking_pids(pid))",
                                    &[&blocker],
                                )
                                .await?
                                .is_some()
                            {
                                return Ok::<_, tokio_postgres::Error>(());
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .context("the end must wait for the bind's session lock")??;
                    holder
                        .query_one(
                            "SELECT id FROM terminals WHERE id = $1 FOR UPDATE NOWAIT",
                            &[&terminal],
                        )
                        .await
                        .context("the pane must still be available to the bind")?;
                    let outcome = gobby_terminals::repository::session_binding::bind_session(
                        holder, terminal, session, uuid(PROJECT), None,
                    )
                    .await?;
                    assert!(matches!(
                        outcome,
                        gobby_terminals::repository::session_binding::BindOutcome::Bound { .. }
                    ));
                    anyhow::Ok(())
                })
                .await
        };
        let concurrent = async { tokio::join!(drain.pass(), bind) };
        let (pass, bound) = tokio::select! {
            results = concurrent => results,
            closed = connection => {
                closed.context("bind lock observer connection failed")?;
                anyhow::bail!("bind lock observer closed early");
            }
        };
        bound?;
        assert_eq!(pass?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(fixture.pane().await?, json!(["live", null]));
        Ok(())
    })
}

async fn cut_unmanaged_end(fixture: &Fixture) -> anyhow::Result<Value> {
    let first = Lifetime::new(fixture, Some(Hold::AfterCommit))?;
    let (pass, cut) = tokio::join!(first.pass(), async {
        tokio::time::timeout(PROMPT, first.end.reached.notified())
            .await
            .context("the no-run end never reached its first post-commit effect")?;
        let cut = stored_session(fixture).await;
        first.stop.settle_ends(None).await;
        cut
    });
    assert_eq!(pass?, (0, 1));
    cut
}

#[test]
fn the_drain_does_not_end_a_resumed_unmanaged_session_without_a_newer_turn() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        let cut = cut_unmanaged_end(&fixture).await?;
        assert_eq!(cut["status"], "expired");
        assert_eq!(cut["pending_session_end"]["spool_key"], ENVELOPE);
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'active' WHERE id = '{SESSION}'"
            ))
            .await?;
        assert_eq!(
            stored_session(&fixture).await?["pending_session_end"],
            json!({"superseded_keys": [ENVELOPE]})
        );

        let drain = Lifetime::new(&fixture, None)?;
        drain.pass().await?;
        let resumed = stored_session(&fixture).await?;
        assert_eq!(resumed["status"], "active");
        assert_eq!(resumed["pending_session_end"], Value::Null);
        assert_eq!(drain.end.count("ReleasePlanningLocks"), 0);
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        Ok(())
    })
}

#[test]
fn a_second_end_and_resume_preserve_an_older_superseded_key() -> anyhow::Result<()> {
    run(async |fixture| {
        assert_eq!(
            exercise_second_end(&fixture, true).await?,
            [json!("superseded_hook")]
        );
        Ok(())
    })
}

#[test]
fn a_second_end_keeps_the_delivery_key_of_the_pending_end_it_replaces() -> anyhow::Result<()> {
    run(async |fixture| {
        assert_eq!(
            exercise_second_end(&fixture, false).await?,
            [json!("superseded_hook")]
        );
        Ok(())
    })
}

async fn exercise_second_end(fixture: &Fixture, resume_first: bool) -> anyhow::Result<Vec<Value>> {
    let queued = spool_unmanaged(fixture)?;
    fixture
        .seed_task(json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]))
        .await?;
    let cut = cut_unmanaged_end(fixture).await?;
    assert_eq!(cut["pending_session_end"]["spool_key"], ENVELOPE);
    if resume_first {
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'active' WHERE id = '{SESSION}'"
            ))
            .await?;
    }
    let next = Lifetime::new(fixture, None)?;
    deliver_second_end(fixture, &next).await?;
    let second = stored_session(fixture).await?;
    assert_eq!(
        second["status"], "expired",
        "the new delivery is a real end"
    );
    if !resume_first {
        assert_eq!(planning_labels(fixture).await?, json!(["retained"]));
    }
    assert_eq!(
        second["pending_session_end"],
        json!({"superseded_keys": [ENVELOPE]})
    );

    fixture
        .sql(&format!(
            "UPDATE sessions SET status = 'active' WHERE id = '{SESSION}'"
        ))
        .await?;
    next.pass().await?;
    let resumed = stored_session(fixture).await?;
    assert_eq!(resumed["status"], "active");
    assert_eq!(resumed["pending_session_end"], Value::Null);
    assert!(!queued.exists());
    quarantined(fixture)
}

#[test]
fn a_second_end_leaves_the_old_debt_queued_when_cleanup_is_refused() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        let labels = json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]);
        fixture.seed_task(labels.clone()).await?;
        let cut = cut_unmanaged_end(&fixture).await?;
        assert_eq!(cut["pending_session_end"]["spool_key"], ENVELOPE);

        let next = Lifetime::new(&fixture, Some(Hold::RejectCleanup))?;
        deliver_second_end(&fixture, &next).await?;
        let second = stored_session(&fixture).await?;
        assert_eq!(second["pending_session_end"], cut["pending_session_end"]);
        assert_eq!(second["status"], "expired");
        assert!(queued.exists());
        assert_eq!(planning_labels(&fixture).await?, labels);

        let retry = Lifetime::new(&fixture, None)?;
        assert_eq!(retry.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(planning_labels(&fixture).await?, json!(["retained"]));
        assert_eq!(
            stored_session(&fixture).await?["pending_session_end"],
            Value::Null
        );
        Ok(())
    })
}

async fn planning_labels(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json("SELECT labels FROM tasks WHERE id = $1", TASK)
        .await
}

async fn deliver_second_end(fixture: &Fixture, next: &Lifetime) -> anyhow::Result<()> {
    let (_, mut delivery) = hook_delivery(
        fixture,
        handles(Arc::clone(&fixture.pool), &fixture.homes),
        None,
        &next.deliveries,
    )?;
    delivery.admitted_header = Some("n-1767225600001-second-end".into());
    delivery.agent_run = false;
    delivery
        .envelope
        .input_data
        .as_object_mut()
        .context("hook object")?
        .remove("terminal_context");
    next.door
        .execute(delivery)
        .await
        .map_err(|error| anyhow::anyhow!("second end: {error:?}"))?;
    Ok(())
}

#[test]
fn the_drain_retires_a_superseded_key_only_after_the_archive() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        fixture.sql(&format!("UPDATE sessions
             SET pending_session_end = jsonb_build_object('superseded_keys', jsonb_build_array('{ENVELOPE}'))
             WHERE id = '{SESSION}'" )).await?;
        fixture.sql(&format!("BEGIN;
             SET LOCAL ROLE NONE;
             CREATE FUNCTION reject_key_removal() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'test key removal refusal'; END; $$;
             CREATE TRIGGER reject_key_removal BEFORE UPDATE OF pending_session_end ON sessions
             FOR EACH ROW WHEN (OLD.id = '{SESSION}' AND NEW.pending_session_end IS DISTINCT FROM OLD.pending_session_end)
             EXECUTE FUNCTION reject_key_removal();
             COMMIT" )).await?;
        let refused = fixture
            .sql(&format!(
                "UPDATE sessions SET pending_session_end = NULL WHERE id = '{SESSION}'"
            ))
            .await
            .expect_err("the key-removal trigger refuses the lane's role");
        let db_error = refused
            .downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::as_db_error)
            .context("the trigger returns a database error")?;
        assert_eq!(db_error.message(), "test key removal refusal");
        assert_eq!(db_error.code(), &SqlState::RAISE_EXCEPTION);
        let first = Lifetime::new(&fixture, None)?;
        let error = first
            .pass()
            .await
            .expect_err("the retirement write was refused");
        assert_eq!(
            error.to_string(),
            "the drain pass failed: Ordinary { message: \"hub hook drain: PostgreSQL statement failed\" }"
        );
        assert!(!queued.exists());
        // After the drain, a missing archive is reported by the reason assertion below.
        std::fs::create_dir_all(inbox(&fixture).join("quarantine"))?;
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        assert_eq!(
            stored_session(&fixture).await?["pending_session_end"],
            json!({"superseded_keys": [ENVELOPE]})
        );

        fixture
            .sql("BEGIN; SET LOCAL ROLE NONE; DROP TRIGGER reject_key_removal ON sessions; COMMIT")
            .await?;
        Lifetime::new(&fixture, None)?.pass().await?;
        let recovered = stored_session(&fixture).await?;
        assert_eq!(recovered["status"], "active");
        assert_eq!(recovered["pending_session_end"], Value::Null);
        Ok(())
    })
}

#[test]
fn a_new_live_status_supersedes_the_key_and_clears_a_keyless_mark() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.sql(&format!("UPDATE sessions SET status = 'expired',
            pending_session_end = jsonb_build_object('spool_key', '{ENVELOPE}') WHERE id = '{SESSION}';
            UPDATE sessions SET status = 'future_live_status' WHERE id = '{SESSION}'")).await?;
        let resumed = stored_session(&fixture).await?;
        assert_eq!(
            resumed["pending_session_end"],
            json!({"superseded_keys": [ENVELOPE]})
        );
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'expired',
            pending_session_end = '{{\"run_id\":null}}'::jsonb WHERE id = '{SESSION}';
            UPDATE sessions SET status = 'active' WHERE id = '{SESSION}'"
            ))
            .await?;
        assert_eq!(
            stored_session(&fixture).await?["pending_session_end"],
            Value::Null
        );
        std::fs::write(fixture.homes.home.join("machine_id"), HUB)?;
        Lifetime::new(&fixture, None)?.pass().await?;
        assert_eq!(stored_session(&fixture).await?["status"], "active");
        Ok(())
    })
}

#[test]
fn a_delivery_for_a_deleted_session_is_archived_without_resurrecting_it() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'expired',
            pending_session_end = jsonb_build_object('spool_key', '{ENVELOPE}',
                'machine_id', machine_id, 'project_id', project_id, 'run_id', NULL, 'attempt', NULL)
            WHERE id = '{SESSION}'"
            ))
            .await?;
        fixture
            .sql(&format!("DELETE FROM sessions WHERE id = '{SESSION}'"))
            .await?;
        let drain = Lifetime::new(&fixture, None)?;
        drain.pass().await?;
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        let count = fixture
            .json(
                "SELECT to_jsonb(count(*)) FROM sessions WHERE id = $1",
                SESSION,
            )
            .await?;
        assert_eq!(count, 0);
        assert_eq!(drain.end.count(""), 0);
        Ok(())
    })
}

#[test]
fn a_pruned_sessions_superseded_end_creates_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        assert_eq!(
            exercise_pruned_replay(&fixture, false).await?,
            0,
            "planning locks released"
        );
        Ok(())
    })
}

#[test]
fn a_pruned_sessions_superseded_end_cannot_end_its_replacement() -> anyhow::Result<()> {
    run(async |fixture| {
        assert_eq!(
            exercise_pruned_replay(&fixture, true).await?,
            0,
            "planning locks released"
        );
        Ok(())
    })
}

#[test]
fn a_provider_id_without_an_internal_match_replays_the_end() -> anyhow::Result<()> {
    run(async |fixture| {
        let provider_id = Uuid::new_v4().to_string();
        fixture
            .sql(&format!(
                "UPDATE sessions SET external_id = '{provider_id}' WHERE id = '{SESSION}'"
            ))
            .await?;
        let queued = spool_unmanaged(&fixture)?;
        set_replay_identity(&queued, &provider_id, &provider_id, None)?;

        assert_eq!(Lifetime::new(&fixture, None)?.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(stored_session(&fixture).await?["status"], "expired");
        Ok(())
    })
}

#[test]
fn a_header_equal_to_the_provider_id_still_resolves_its_ended_internal_session()
-> anyhow::Result<()> {
    run(async |fixture| {
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'expired' WHERE id = '{OTHER}';
             UPDATE sessions SET external_id = '{OTHER}' WHERE id = '{SESSION}'"
            ))
            .await?;
        let queued = spool_unmanaged(&fixture)?;
        set_replay_identity(&queued, OTHER, OTHER, None)?;

        assert_eq!(Lifetime::new(&fixture, None)?.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        assert_eq!(stored_session(&fixture).await?["status"], "active");
        Ok(())
    })
}

#[test]
fn a_queued_end_with_conflicting_internal_ids_ends_neither_session() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        set_replay_identity(&queued, SESSION, "end-lane-live", Some(OTHER))?;
        let other_status = "SELECT to_jsonb(status) FROM sessions WHERE id = $1";

        assert_eq!(Lifetime::new(&fixture, None)?.pass().await?, (1, 0));
        assert_eq!(stored_session(&fixture).await?["status"], "active");
        assert_eq!(fixture.json(other_status, OTHER).await?, "active");
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        Ok(())
    })
}

#[test]
fn an_internal_id_lookup_error_keeps_the_end_queued_for_retry() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = spool_unmanaged(&fixture)?;
        // Use the same UUID for both claims to expose an unsafe provider fallback on error.
        fixture
            .sql(&format!(
                "UPDATE sessions SET external_id = '{SESSION}' WHERE id = '{SESSION}'"
            ))
            .await?;
        set_replay_identity(&queued, SESSION, SESSION, None)?;
        fixture.sql(&format!(
            "BEGIN;
             SET LOCAL ROLE NONE;
             CREATE SEQUENCE end_identity_reads;
             GRANT SELECT, USAGE ON SEQUENCE end_identity_reads TO gobby_daemon_runtime;
             CREATE FUNCTION end_identity_read_probe(candidate uuid) RETURNS boolean
             LANGUAGE plpgsql AS $$
             BEGIN
                 IF candidate = '{SESSION}'::uuid
                     AND btrim(current_query()) LIKE '%WHERE s.id = $1' THEN
                     PERFORM nextval('end_identity_reads');
                     RAISE EXCEPTION 'test internal session lookup refusal';
                 END IF;
                 RETURN true;
             END $$;
             ALTER TABLE sessions RENAME TO end_identity_sessions;
             CREATE VIEW sessions AS SELECT * FROM end_identity_sessions WHERE end_identity_read_probe(id);
             GRANT SELECT, UPDATE ON sessions TO gobby_daemon_runtime;
             COMMIT"
        )).await?;

        let failed = Lifetime::new(&fixture, None)?.pass().await?;
        let hit: bool = fixture
            .pool
            .get()
            .await?
            .query_one("SELECT is_called FROM end_identity_reads", &[])
            .await?
            .get(0);
        assert!(
            hit,
            "the internal session lookup reached the exact failing query"
        );
        assert_eq!(failed, (0, 1));
        assert!(queued.exists());
        assert_eq!(stored_session(&fixture).await?["status"], "active");

        fixture
            .sql(
                "BEGIN;
             SET LOCAL ROLE NONE;
             DROP VIEW sessions;
             ALTER TABLE end_identity_sessions RENAME TO sessions;
             DROP FUNCTION end_identity_read_probe(uuid);
             DROP SEQUENCE end_identity_reads;
             COMMIT",
            )
            .await?;
        assert_eq!(Lifetime::new(&fixture, None)?.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(stored_session(&fixture).await?["status"], "expired");
        Ok(())
    })
}

fn set_replay_identity(
    queued: &Path,
    header: &str,
    provider_id: &str,
    terminal_session_id: Option<&str>,
) -> anyhow::Result<()> {
    let mut envelope: Value = serde_json::from_slice(&std::fs::read(queued)?)?;
    envelope["headers"]["X-Gobby-Session-Id"] = json!(header);
    envelope["input_data"]["session_id"] = json!(provider_id);
    if let Some(session_id) = terminal_session_id {
        envelope["input_data"]["terminal_context"] = json!({"gobby_session_id": session_id});
    }
    std::fs::write(queued, serde_json::to_vec(&envelope)?)?;
    Ok(())
}

async fn exercise_pruned_replay(fixture: &Fixture, replace: bool) -> anyhow::Result<usize> {
    use gobby_core::postgres_pool::{Transaction, TransactionError};
    use gobby_sessions::expiry::{HandoffCandidate, ReleasedTerminals};
    use gobby_sessions::jobs::{ExpirySettings, ExpiryStep, run_expiry_step};
    use gobby_sessions::mutate::StatusSink;

    struct NoTerminals;
    impl ReleasedTerminals for NoTerminals {
        fn released_handoff_sessions<'a>(
            &'a self,
            _: &'a Transaction<'_>,
            _: &'a [HandoffCandidate],
        ) -> BoxFut<'a, Result<Vec<Uuid>, TransactionError>> {
            panic!("pruning does not query terminal handoffs")
        }
    }

    let queued = spool_unmanaged(fixture)?;
    fixture
        .sql(&format!(
            "UPDATE sessions SET status = 'expired', transcript_path = NULL,
            updated_at = now() - interval '2 hours', pending_session_end =
                jsonb_build_object('superseded_keys', jsonb_build_array('{ENVELOPE}'))
            WHERE id = '{SESSION}'"
        ))
        .await?;
    let settings = ExpirySettings {
        idle_minutes: 30.0,
        stale_hours: 24.0,
        machine_id: Some(uuid(HUB)),
    };
    let sink: StatusSink = Arc::new(|_| {});
    let deleted = fixture
        .pool
        .transaction(None, async |tx| {
            run_expiry_step(
                tx,
                ExpiryStep::PruneEmpty,
                None,
                &settings,
                &NoTerminals,
                &sink,
            )
            .await
        })
        .await?;
    assert_eq!(deleted, 1);
    if replace {
        fixture.sql(&format!("INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, status, session_type, created_at)
                VALUES (gen_random_uuid(), 'end-lane-live', '{HUB}', 'claude', '{PROJECT}', 'active', 'terminal', now())")).await?;
    }
    let sessions =
        "SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s WHERE project_id = $1";
    let before = fixture.json(sessions, PROJECT).await?;
    let drain = Lifetime::new(fixture, None)?;
    drain.pass().await?;
    assert_eq!(fixture.json(sessions, PROJECT).await?, before);
    assert!(!queued.exists());
    assert_eq!(quarantined(fixture)?, [json!("superseded_hook")]);
    Ok(drain.end.count("ReleasePlanningLocks"))
}

#[test]
fn a_refused_release_keeps_the_mark_and_the_delivery() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        fixture.seed_steps().await?;
        fixture
            .sql(&format!(
                "UPDATE agent_step_instances
                 SET snapshot_json = '{{\"steps\":[{{\"name\":\"finish\"}}]}}'::jsonb,
                     variables = '{{\"step_workflow_complete\":true}}'::jsonb
                 WHERE session_id = '{SESSION}'"
            ))
            .await?;

        let failed = dead_replay(&fixture, Some(Hold::RejectCleanup))?;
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
        bind_replay_pane(&fixture).await?;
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
        assert_eq!(
            restarted["session"]["pending_session_end"],
            json!({"superseded_keys": [ENVELOPE]})
        );

        let next = Lifetime::new(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0));
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        let cleared = rows(&fixture).await?;
        assert_eq!(cleared["session"]["pending_session_end"], Value::Null);
        assert_eq!(cleared["run"], restarted["run"]);
        assert_eq!(cleared["task"], restarted["task"]);
        assert_eq!(fixture.steps(SESSION).await?, 1);
        assert!(next.deliveries.runs().is_empty());
        Ok(())
    })
}

#[test]
fn a_resume_during_recovery_protects_the_new_sessions_resources() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        fixture
            .seed_variables(json!({EPIC: "/end-lane/old"}))
            .await?;
        cut_after_commit(&fixture).await?;
        let recovery = Lifetime::new(&fixture, Some(Hold::BeforeStepCleanup))?;
        let (pass, resumed) = tokio::join!(recovery.pass(), async {
            tokio::time::timeout(PROMPT, recovery.end.reached.notified())
                .await
                .context("the drain never reached post-unbind cleanup")?;
            assert_eq!(fixture.variables().await?[EPIC], Value::Null);
            fixture
                .sql(&format!(
                    "UPDATE sessions SET status = 'active' WHERE id = '{SESSION}';
                INSERT INTO session_variables (session_id, variables)
                VALUES ('{SESSION}', '{{\"{EPIC}\":\"/end-lane/new\"}}'::jsonb)
                ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables"
                ))
                .await?;
            fixture.seed_steps().await?;
            let resumed = rows(&fixture).await;
            recovery.end.proceed.notify_one();
            resumed
        });
        pass?;
        let resumed = resumed?;
        let settled = rows(&fixture).await?;
        assert_eq!(settled["run"], resumed["run"]);
        assert_eq!(settled["task"], resumed["task"]);
        assert_eq!(settled["session"]["status"], "active");
        assert_eq!(
            settled["session"]["pending_session_end"]["spool_key"],
            Value::Null
        );
        assert_eq!(fixture.variables().await?[EPIC], "/end-lane/new");
        assert_eq!(fixture.steps(SESSION).await?, 1);
        if queued.exists() {
            Lifetime::new(&fixture, None)?.pass().await?;
            assert!(!queued.exists());
        }
        assert_eq!(rows(&fixture).await?["session"]["status"], "active");
        assert_eq!(fixture.steps(SESSION).await?, 1);
        Ok(())
    })
}

#[test]
fn a_reused_run_id_does_not_authorize_the_old_attempt() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        assert_eq!(cut["session"]["pending_session_end"]["spool_key"], ENVELOPE);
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
        assert_eq!(checked["session"]["pending_session_end"], Value::Null);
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
        bind_replay_pane(&fixture).await?;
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
        assert_eq!(
            owner["session"]["pending_session_end"],
            json!({"superseded_keys": [ENVELOPE]})
        );
        let processor = fixture
            .lanes
            .processor()
            .context("the end lane's processor")?;
        let session = uuid(SESSION);
        processor
            .register(session, &fixture.homes.transcript, "claude")
            .await
            .map_err(|error| anyhow::anyhow!("register the new owner: {error:?}"))?;
        let registration = processor
            .state(session)
            .context("new owner's registration")?;
        let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        let next = Lifetime::over(&fixture, None, handles, Some(Arc::clone(processor)))?;
        next.pass().await?;
        let cleared = rows(&fixture).await?;
        assert_eq!(cleared["session"]["agent_run_id"], newer_run.to_string());
        assert_eq!(cleared["session"]["pending_session_end"], Value::Null);
        assert_eq!(cleared["run"], owner["run"]);
        assert_eq!(cleared["task"], owner["task"]);
        assert_eq!(processor.state(session), Some(registration));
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
        bind_replay_pane(&fixture).await?;
        let (cut, _) = cut_after_commit(&fixture).await?;
        let a = Lifetime::new(&fixture, None)?;
        let b = Lifetime::new(&fixture, None)?;
        let (left, right) = tokio::join!(a.pass(), b.pass());
        left?;
        right?;
        let settled = rows(&fixture).await?;
        assert_only_spawn_lease_released(&cut["run"], &settled["run"])?;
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
        bind_replay_pane(&fixture).await?;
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
        bind_replay_pane(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET pending_terminal_action = 'fail',
                 pending_terminal_reason = 'health sweep won', termination_requested_at = now()
                 WHERE id = '{RUN}' AND status IN ('running', 'pending')"
            ))
            .await?;

        let pending = dead_replay(&fixture, None)?;
        assert_eq!(pending.pass().await?, (0, 1));
        let held = rows(&fixture).await?;
        assert_eq!(held["session"]["status"], "expired");
        assert_eq!(
            held["session"]["pending_session_end"]["spool_key"],
            ENVELOPE
        );
        assert_eq!(held["run"]["status"], "running");
        assert_eq!(held["run"]["pending_terminal_action"], "fail");
        assert_eq!(
            held["task"]["labels"],
            json!([format!("{PLAN_LABEL}{SESSION}"), "retained"])
        );
        assert_eq!(pending.end.count("ReleasePlanningLocks"), 0);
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
        bind_replay_pane(&fixture).await?;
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
        assert_eq!(
            exercise_live_end_admission(&fixture, false).await?,
            Value::Null
        );
        Ok(())
    })
}

#[test]
fn an_orphan_scan_leaves_the_releases_to_the_live_end_until_it_stops() -> anyhow::Result<()> {
    run(async |fixture| {
        assert_eq!(
            exercise_live_end_admission(&fixture, true).await?,
            Value::Null
        );
        Ok(())
    })
}

async fn exercise_live_end_admission(
    fixture: &Fixture,
    remove_spool: bool,
) -> anyhow::Result<Value> {
    let queued = seed_queued_run(fixture).await?;
    let lifetime = Lifetime::new(fixture, Some(Hold::AfterCommit))?;
    let (_, mut live) = hook_delivery(
        fixture,
        handles(Arc::clone(&fixture.pool), &fixture.homes),
        None,
        &lifetime.deliveries,
    )?;
    live.admitted_header = Some(ENVELOPE.into());
    let during = async {
        tokio::time::timeout(PROMPT, lifetime.end.reached.notified())
            .await
            .context("the live end never reached its post-commit effect")?;
        let before = rows(fixture).await?;
        assert_eq!(
            before["session"]["pending_session_end"]["spool_key"],
            ENVELOPE
        );
        if remove_spool {
            std::fs::remove_file(&queued)?;
            assert!(!queued.exists());
            let (_, headerless) = hook_delivery(
                fixture,
                handles(Arc::clone(&fixture.pool), &fixture.homes),
                None,
                &lifetime.deliveries,
            )?;
            let _ = tokio::time::timeout(PROMPT, lifetime.door.execute(headerless)).await?;
        }
        let (sweep_a, sweep_b, drained) =
            tokio::join!(sweep(fixture), sweep(fixture), lifetime.pass());
        assert!(sweep_a?.is_empty());
        assert!(sweep_b?.is_empty());
        assert_eq!(drained?, (0, u64::from(!remove_spool)));
        assert_eq!(queued.exists(), !remove_spool);
        assert_eq!(rows(fixture).await?, before);
        assert_eq!(lifetime.end.count("ReleasePlanningLocks"), 0);
        anyhow::Ok(())
    };
    tokio::select! {
        result = during => result?,
        _ = lifetime.door.execute(live) => anyhow::bail!("the held live end returned first"),
    }

    let retry = Lifetime::new(fixture, None)?;
    retry.pass().await?;
    assert!(!queued.exists());
    assert_eq!(retry.end.count("ReleasePlanningLocks"), 1);
    Ok(rows(fixture).await?["session"]["pending_session_end"].take())
}

#[test]
fn a_headerless_first_end_does_not_create_a_recovery_mark() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        std::fs::remove_file(queued)?;
        let lifetime = Lifetime::new(&fixture, Some(Hold::AfterCommit))?;
        let (_, live) = hook_delivery(
            &fixture,
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            None,
            &lifetime.deliveries,
        )?;
        tokio::select! {
            result = async {
                tokio::time::timeout(PROMPT, lifetime.end.reached.notified()).await?;
                let held = rows(&fixture).await?;
                assert_eq!(held["session"]["status"], "expired");
                assert_eq!(held["session"]["pending_session_end"], Value::Null);
                anyhow::Ok(())
            } => result,
            _ = lifetime.door.execute(live) => anyhow::bail!("the held live end returned first"),
        }
    })
}

/// A cut after the run and session commit leaves only the owned releases for the next drain.
#[test]
fn an_end_cut_after_commit_replays_the_owed_releases() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        fixture.seed_pane().await?;
        seed_completed_step_with_other(&fixture).await?;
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
        fixture
            .sql(&format!(
                "INSERT INTO completion_subscribers (completion_id, session_id)
                     VALUES ('{RUN}', '{OTHER}')"
            ))
            .await?;
        let (cut, pass) = cut_after_commit(&fixture).await?;
        assert_eq!(cut["session"]["status"], "expired");
        assert_eq!(cut["run"]["status"], "success", "same commit as expiry");
        assert_eq!(cut["session"]["pending_session_end"]["spool_key"], ENVELOPE);
        let mark = cut["session"]["pending_session_end"]
            .as_object()
            .context("a stored end mark")?;
        let mut keys: Vec<_> = mark.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["attempt", "machine_id", "project_id", "run_id", "spool_key"]
        );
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

        let subscriber_state = "SELECT jsonb_build_array(
          (SELECT count(*) FROM completion_subscribers WHERE completion_id = $1::uuid),
          (SELECT count(*) FROM inter_session_messages WHERE message_type = 'completion_notification'
             AND to_session = (SELECT parent_session_id FROM agent_runs WHERE id = $1::uuid)
             AND metadata_json::jsonb->>'completion_id' = $1::uuid::text))";
        crate::completion_delivery::tests::recover_session_end_completion(&fixture.pool, uuid(HUB))
            .await?;
        assert_eq!(fixture.json(subscriber_state, RUN).await?, json!([0, 1]));
        let next = Lifetime::new(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0), "the next drain settles it");
        assert!(!queued.exists());
        assert!(quarantined(&fixture)?.is_empty());
        let settled = rows(&fixture).await?;
        assert_only_spawn_lease_released(&cut["run"], &settled["run"])?;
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
        crate::completion_delivery::tests::recover_session_end_completion(&fixture.pool, uuid(HUB))
            .await?;
        assert_eq!(fixture.json(subscriber_state, RUN).await?, json!([0, 1]));
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn an_archived_end_leaves_the_dead_runs_settlement_to_the_sweep() -> anyhow::Result<()> {
    run(async |fixture| {
        let (drain, _) = archive_end_after_a_later_turn(&fixture).await?;
        let deliveries = Arc::new(Deliveries::default());
        let (ended, _) = with_spawn_worker(&fixture, async |handles| {
            sweep_over(&fixture, false, Arc::clone(&deliveries), handles, None).await
        })
        .await?;
        let settled = rows(&fixture).await?;
        let notices = deliveries.runs();
        let auto_link = drain.end.count("EnqueueAutoLink");
        let summary = drain.end.count("DispatchSummary");
        // The sweep settles the dead run after archival without replaying SessionEnd effects.
        assert_eq!(
            (
                ended,
                &settled["session"]["status"],
                &settled["run"]["status"],
                &settled["task"]["claimed_by_session_id"],
                &settled["task"]["labels"],
                notices,
                auto_link,
                summary,
            ),
            (
                vec![uuid(RUN)],
                &json!("expired"),
                &json!("error"),
                &json!(SESSION),
                &json!([format!("{PLAN_LABEL}{SESSION}"), "retained"]),
                Vec::<Uuid>::new(),
                0,
                0,
            )
        );
        Ok(())
    })
}

#[test]
fn an_archived_end_leaves_a_live_resumed_run_untouched() -> anyhow::Result<()> {
    run(async |fixture| {
        let (drain, active) = archive_end_after_a_later_turn(&fixture).await?;
        let deliveries = Arc::new(Deliveries::default());
        assert!(
            sweep_with_pane(&fixture, true, Arc::clone(&deliveries))
                .await?
                .is_empty()
        );
        assert_eq!(rows(&fixture).await?, active);
        assert!(deliveries.runs().is_empty());
        assert_eq!(drain.pass().await?, (0, 0));
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        assert_eq!(drain.end.count(""), 0);
        Ok(())
    })
}

async fn archive_end_after_a_later_turn(fixture: &Fixture) -> anyhow::Result<(Lifetime, Value)> {
    let queued = seed_end_with_claim(fixture).await?;
    let first = Lifetime::new(fixture, Some(Hold::FirstStep))?;
    let (pass, active) = tokio::join!(first.pass(), async {
        tokio::time::timeout(PROMPT, first.end.reached.notified())
            .await
            .context("the end never reached its first step")?;
        let active = rows(fixture).await?;
        first.stop.settle_ends(None).await;
        anyhow::Ok(active)
    });
    let active = active?;
    assert_eq!(pass?, (0, 1), "a cut end stays queued");
    assert!(queued.exists());
    assert_eq!(active["session"]["status"], "active");
    assert_eq!(active["run"]["status"], "running");
    assert_eq!(active["task"]["claimed_by_session_id"], SESSION);
    assert_eq!(rows(fixture).await?, active, "the cut writes nothing");
    assert!(first.deliveries.runs().is_empty());

    // Set only the timestamp used by the existing archive fence. The sweep reads the pane,
    // run, session counters and any attested turn generation, which this leaves unchanged.
    fixture
        .sql(&format!(
            "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
             VALUES ('session:{SESSION}', '{SESSION}', 'session:{SESSION}',
                 '{{\"turn_lifecycle\": {{\"started_at\": \"2026-01-01T00:00:01Z\"}}}}'::jsonb)"
        ))
        .await?;
    let drain = Lifetime::new(fixture, None)?;
    std::fs::create_dir_all(inbox(fixture).join("quarantine"))?;
    drain.pass().await?;
    assert!(!queued.exists());
    assert_eq!(quarantined(fixture)?, [json!("superseded_hook")]);
    assert_eq!(drain.end.count(""), 0, "the archive never enters the lane");
    assert!(drain.deliveries.runs().is_empty());
    assert_eq!(
        rows(fixture).await?,
        active,
        "the archive writes no end state"
    );
    Ok((drain, active))
}

fn terminal_proof_extensions(presence: Presence, progress: Arc<StartupProgress>) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert_shared(progress);
    extensions.insert(SweepHost {
        ports: Arc::new(SweepPanes {
            host: None,
            presence,
            probes: AtomicUsize::new(0),
        }),
        sessions: Arc::new(|_| {}),
    });
    extensions
}

#[cfg(unix)]
fn with_terminal_proof(
    fixture: &Fixture,
    handles: LaneHandles,
    presence: Presence,
    progress: Arc<StartupProgress>,
    hold: Option<Hold>,
) -> anyhow::Result<Lifetime> {
    let extensions = terminal_proof_extensions(presence, progress);
    Lifetime::over_extensions(fixture, hold, handles, None, extensions, REPLAY_GUARD)
}

#[cfg(unix)]
async fn bind_replay_pane(fixture: &Fixture) -> anyhow::Result<()> {
    fixture.seed_pane().await?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET terminal_id = '{PANE}' WHERE id = '{RUN}';
             UPDATE terminals SET agent_run_id = '{RUN}' WHERE id = '{PANE}'"
        ))
        .await
}

#[cfg(not(unix))]
async fn bind_replay_pane(_fixture: &Fixture) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(unix)]
struct ReplayWorker {
    peer: tokio::sync::Mutex<tokio::net::UnixStream>,
    _driver: ExchangeDriver,
}

#[cfg(unix)]
impl ReplayWorker {
    fn install(handles: &mut LaneHandles) -> anyhow::Result<Self> {
        use tokio::sync::{mpsc, watch};

        let (link, peer) = crate::lifecycle::worker_channel::WorkerLink::test_pair()?;
        let (retire, _retires) = mpsc::unbounded_channel();
        let session = WorkerSession::new(1).expect("the fixture worker generation is nonzero");
        let (driver, client) = ExchangeDriver::spawn(link, session, retire.clone());
        let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
        handles.worker_ops = Arc::new(WorkerOps::new(watch::channel(Some(ops)).1));
        Ok(Self {
            peer: peer.into(),
            _driver: driver,
        })
    }
}

#[cfg(unix)]
async fn answer_replay_worker(peer: &mut tokio::net::UnixStream) {
    use tokio::io::AsyncWriteExt;

    let request = crate::lifecycle::worker_channel::read_frame(peer, 64 * 1024)
        .await
        .expect("read the replay spawn check");
    let mut worker = FakeWorker::answering([Answer::Reply(json!([]))]);
    let reply = worker
        .exchange(&request, 64 * 1024)
        .await
        .expect("answer the replay spawn check");
    assert_eq!(
        worker.frames(),
        [(
            "terminal_spawns_in_doubt".into(),
            json!({"terminal_ids": [PANE]})
        )]
    );
    peer.write_u32(u32::try_from(reply.len()).expect("a bounded reply"))
        .await
        .expect("write the replay spawn check reply length");
    peer.write_all(&reply)
        .await
        .expect("write the replay spawn check reply");
}

fn dead_replay_lifetime(
    fixture: &Fixture,
    hold: Option<Hold>,
    handles: LaneHandles,
    processor: Option<Arc<Processor>>,
    budget: Duration,
) -> anyhow::Result<Lifetime> {
    #[cfg(unix)]
    {
        let mut handles = handles;
        let worker = ReplayWorker::install(&mut handles)?;
        let progress = Arc::new(StartupProgress::new());
        progress.mark_recovery_ready();
        let extensions = terminal_proof_extensions(Presence::Absent, progress);
        let mut lifetime =
            Lifetime::over_extensions(fixture, hold, handles, processor, extensions, budget)?;
        lifetime.replay_worker = Some(worker);
        Ok(lifetime)
    }
    #[cfg(not(unix))]
    Lifetime::over_extensions(fixture, hold, handles, processor, Extensions::new(), budget)
}

fn dead_replay(fixture: &Fixture, hold: Option<Hold>) -> anyhow::Result<Lifetime> {
    dead_replay_lifetime(
        fixture,
        hold,
        handles(Arc::clone(&fixture.pool), &fixture.homes),
        None,
        REPLAY_GUARD,
    )
}

#[cfg(unix)]
async fn assert_managed_end_settled(fixture: &Fixture, drain: &Lifetime) -> anyhow::Result<()> {
    assert_eq!(drain.pass().await?, (1, 0));
    let settled = rows(fixture).await?;
    assert_eq!(settled["session"]["status"], "expired");
    assert_eq!(settled["run"]["status"], "success");
    assert_eq!(settled["task"]["claimed_by_session_id"], SESSION);
    assert_eq!(settled["task"]["labels"], json!(["retained"]));
    assert_eq!(drain.deliveries.runs(), [uuid(RUN)]);
    assert_eq!(drain.pass().await?, (0, 0));
    assert!(sweep(fixture).await?.is_empty());
    assert_eq!(rows(fixture).await?, settled);
    assert_eq!(drain.deliveries.runs(), [uuid(RUN)]);
    for step in ["EnqueueAutoLink", "DispatchSummary"] {
        assert_eq!(drain.end.count(step), 1, "{step}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn the_drain_settles_an_unmarked_end_for_a_proven_dead_terminal_once() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        with_spawn_worker(&fixture, async |handles| {
            let progress = Arc::new(StartupProgress::new());
            progress.mark_recovery_ready();
            let drain = with_terminal_proof(&fixture, handles, Presence::Absent, progress, None)?;
            assert_managed_end_settled(&fixture, &drain).await?;
            assert!(!queued.exists());
            Ok(())
        })
        .await?;
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn the_drain_retains_an_unmarked_end_if_its_terminal_returns_during_admission() -> anyhow::Result<()>
{
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        retain_until_dead(&fixture, &queued, Presence::LiveAfterFirstProbe).await
    })
}

#[cfg(unix)]
#[test]
fn the_drain_retains_an_unmarked_end_for_a_live_terminal() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        retain_until_dead(&fixture, &queued, Presence::Live).await
    })
}

#[cfg(unix)]
async fn retain_until_dead(
    fixture: &Fixture,
    queued: &Path,
    presence: Presence,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(inbox(fixture).join("quarantine"))?;
    let before = rows(fixture).await?;
    with_spawn_worker(fixture, async |handles| {
        let progress = Arc::new(StartupProgress::new());
        progress.mark_recovery_ready();
        let drain = with_terminal_proof(fixture, handles, presence, progress, None)?;
        assert_eq!(drain.pass().await?, (0, 1));
        assert!(queued.exists());
        assert!(quarantined(fixture)?.is_empty());
        let retained = rows(fixture).await?;
        assert_eq!(retained["session"]["status"], "active");
        assert_eq!(retained["session"]["pending_session_end"], Value::Null);
        assert_eq!(retained["run"], before["run"]);
        assert_eq!(retained["task"], before["task"]);
        assert!(drain.deliveries.runs().is_empty());
        assert_eq!(drain.end.count("EnqueueAutoLink"), 0);
        assert_eq!(drain.end.count("DispatchSummary"), 0);
        Ok(())
    })
    .await?;

    let dead = dead_replay(fixture, None)?;
    assert_eq!(dead.pass().await?, (1, 0));
    assert!(!queued.exists());
    let settled = rows(fixture).await?;
    assert_eq!(settled["session"]["status"], "expired");
    assert_eq!(settled["session"]["pending_session_end"], Value::Null);
    assert_eq!(settled["run"]["status"], "success");
    assert_eq!(settled["task"]["labels"], json!(["retained"]));
    assert_eq!(dead.pass().await?, (0, 0));
    assert_eq!(rows(fixture).await?, settled);
    assert_eq!(dead.deliveries.runs(), [uuid(RUN)]);
    assert_eq!(dead.end.count("EnqueueAutoLink"), 1);
    assert_eq!(dead.end.count("DispatchSummary"), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_retained_live_end_does_not_block_the_sessions_next_hook() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        std::fs::create_dir_all(inbox(&fixture).join("quarantine"))?;
        let later_path = inbox(&fixture).join("n-1767225600001-later-notification.json");
        let mut later: Value = serde_json::from_slice(&std::fs::read(&queued)?)?;
        later["hook_type"] = json!("Notification");
        later["enqueued_at"] = json!("2026-01-01T00:00:00.001Z");
        later["input_data"]["hook_event_name"] = json!("Notification");
        later["input_data"]["message"] = json!("Synthetic notification");
        std::fs::write(&later_path, serde_json::to_vec(&later)?)?;
        with_spawn_worker(&fixture, async |handles| {
            let progress = Arc::new(StartupProgress::new());
            progress.mark_recovery_ready();
            let drain = with_terminal_proof(&fixture, handles, Presence::Live, progress, None)?;
            let drained = drain.pass().await?;
            assert!(!later_path.exists(), "the later notification must run");
            assert!(queued.exists(), "the live end must stay queued");
            assert_eq!(drained, (1, 1));
            assert!(quarantined(&fixture)?.is_empty());
            let retained = rows(&fixture).await?;
            assert_eq!(retained["session"]["status"], "active");
            assert_eq!(retained["run"]["status"], "running");
            assert!(drain.deliveries.runs().is_empty());
            Ok(())
        })
        .await?;
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn the_drain_archives_a_retained_live_end_below_the_response_floor() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        with_spawn_worker(&fixture, async |handles| {
            let progress = Arc::new(StartupProgress::new());
            progress.mark_recovery_ready();
            let drain = with_terminal_proof(&fixture, handles, Presence::Live, progress, None)?;
            assert_eq!(drain.pass().await?, (0, 1));
            let retained = rows(&fixture).await?;
            let mut below_floor: Value = serde_json::from_slice(&std::fs::read(&queued)?)?;
            below_floor["response_capability"] = Value::Null;
            std::fs::write(&queued, serde_json::to_vec(&below_floor)?)?;

            assert_eq!(drain.pass().await?, (1, 0));
            assert!(!queued.exists());
            assert_eq!(
                quarantined(&fixture)?,
                [json!("below_floor_response_capability")]
            );
            assert_eq!(rows(&fixture).await?, retained);
            assert!(drain.deliveries.runs().is_empty());
            assert_eq!(drain.end.count("EnqueueAutoLink"), 0);
            assert_eq!(drain.end.count("DispatchSummary"), 0);
            Ok(())
        })
        .await?;
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn the_drain_archives_an_unmarked_end_if_its_terminal_remains_unknown() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        archive_without_settling(&fixture, &queued, Presence::Unknown).await
    })
}

#[cfg(unix)]
#[test]
fn the_drain_archives_an_unmarked_end_without_a_bound_terminal() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        archive_without_settling(&fixture, &queued, Presence::Unknown).await
    })
}

#[cfg(unix)]
async fn archive_without_settling(
    fixture: &Fixture,
    queued: &Path,
    presence: Presence,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(inbox(fixture).join("quarantine"))?;
    let before = rows(fixture).await?;
    with_spawn_worker(fixture, async |handles| {
        let progress = Arc::new(StartupProgress::new());
        progress.mark_recovery_ready();
        let drain = with_terminal_proof(fixture, handles, presence, progress, None)?;
        drain.pass().await?;
        let after = rows(fixture).await?;
        assert_eq!(after["session"]["status"], "active");
        assert_eq!(after["run"], before["run"]);
        assert_eq!(after["task"], before["task"]);
        assert!(drain.deliveries.runs().is_empty());
        assert_eq!(drain.end.count("EnqueueAutoLink"), 0);
        assert_eq!(drain.end.count("DispatchSummary"), 0);
        assert!(!queued.exists());
        assert_eq!(quarantined(fixture)?, [json!("superseded_hook")]);
        assert_eq!(drain.pass().await?, (0, 0));
        Ok(())
    })
    .await?;
    Ok(())
}

#[cfg(unix)]
async fn seed_parked_resume_original(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                 status, terminal_reason, completed_at)
             VALUES ('{ORIGINAL_RUN}', '{HUB}', '{OTHER}', 'claude', '',
                 'cancelled', 'daemon_stop', now())"
        ))
        .await
}

#[cfg(unix)]
async fn assert_end_retained(
    fixture: &Fixture,
    drain: &Lifetime,
    queued: &std::path::Path,
    before: &Value,
) -> anyhow::Result<()> {
    let pass = drain.pass().await?;
    let after = rows(fixture).await?;
    anyhow::ensure!(
        pass == (0, 1) && queued.exists(),
        "expected retention, got {pass:?}"
    );
    anyhow::ensure!(
        after["session"] == before["session"],
        "the end changed the session"
    );
    anyhow::ensure!(after["run"] == before["run"], "the end changed the run");
    anyhow::ensure!(after["task"] == before["task"], "the end changed the task");
    anyhow::ensure!(
        drain.deliveries.runs().is_empty()
            && drain.end.count("EnqueueAutoLink") == 0
            && drain.end.count("DispatchSummary") == 0,
        "the end executed release effects"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unmarked_end_waits_for_terminal_recovery_and_run_resume() -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (reason, metadata) in [
        ("terminal recovery", Value::Null),
        (
            "reconciliation_pending",
            json!({"reconciliation_pending": true}),
        ),
        (
            "launch_requested without original run",
            json!({"daemon_stop_resume_phase": "launch_requested"}),
        ),
        (
            "prepared with original run",
            json!({"daemon_stop_resume_phase": "prepared", "resumed_from_run_id": ORIGINAL_RUN}),
        ),
    ] {
        let result = run(async |fixture| {
            let queued = seed_end_with_claim(&fixture).await?;
            if metadata["resumed_from_run_id"] == ORIGINAL_RUN {
                seed_parked_resume_original(&fixture).await?;
            }
            let stored_metadata = (!metadata.is_null()).then_some(&metadata);
            fixture
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                    &[&uuid(RUN), &stored_metadata],
                )
                .await?;
            seed_replay_context(&fixture, &queued).await?;
            let before = rows(&fixture).await?;
            with_spawn_worker(&fixture, async |handles| {
                let progress = Arc::new(StartupProgress::new());
                if metadata.is_null() {
                    progress.mark_recovery_pending();
                } else {
                    progress.mark_recovery_ready();
                }
                let drain = with_terminal_proof(
                    &fixture,
                    handles,
                    Presence::Absent,
                    Arc::clone(&progress),
                    None,
                )?;
                assert_end_retained(&fixture, &drain, &queued, &before).await?;

                progress.mark_recovery_ready();
                fixture
                    .sql(&format!(
                        "UPDATE agent_runs SET resume_metadata_json = NULL WHERE id = '{RUN}'"
                    ))
                    .await?;
                assert_managed_end_settled(&fixture, &drain).await?;
                assert!(!queued.exists());
                Ok(())
            })
            .await?;
            Ok(())
        })
        .with_context(|| reason);
        if let Err(error) = result {
            failures.push(format!("{error:#}"));
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unmarked_end_waits_for_the_resume_finalizer_to_succeed() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        seed_parked_resume_original(&fixture).await?;
        let metadata = json!({
            "daemon_stop_resume_phase": "launch_requested",
            "resumed_from_run_id": ORIGINAL_RUN,
        });
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                &[&uuid(RUN), &metadata],
            )
            .await?;
        let before = rows(&fixture).await?;
        let mut finalize_requests = 0;
        with_end_worker(
            &fixture,
            6,
            async |handles| {
                let progress = Arc::new(StartupProgress::new());
                progress.mark_recovery_ready();
                let drain =
                    with_terminal_proof(&fixture, handles, Presence::Absent, progress, None)?;
                assert_end_retained(&fixture, &drain, &queued, &before).await?;
                assert_managed_end_settled(&fixture, &drain).await?;
                assert!(!queued.exists());
                Ok(())
            },
            async |op, params| {
                if op == "terminal_spawns_in_doubt" {
                    assert_eq!(params, &json!({"terminal_ids": [PANE]}));
                    return Ok(Answer::Reply(json!([])));
                }
                assert_eq!(op, "finalize_resume_handoff");
                assert_eq!(
                    params,
                    &json!({
                        "original_run_id": ORIGINAL_RUN,
                        "successor_run_id": RUN,
                        "child_session_id": SESSION,
                    })
                );
                finalize_requests += 1;
                if finalize_requests == 1 {
                    return Ok(Answer::Error("op_failed", "isolated finalizer refusal"));
                }
                assert_eq!(finalize_requests, 2);
                // This parked original owns neither a spawn lease nor subscribers.
                // Persist the consumption and finalization together before acknowledging.
                fixture
                    .sql(&format!(
                        "UPDATE agent_runs SET resume_metadata_json = jsonb_build_object(
                            'daemon_stop_resume_consumed_at', now(),
                            'daemon_stop_resume_consumed_by_run_id', '{RUN}'
                         ), updated_at = now() WHERE id = '{ORIGINAL_RUN}';
                         UPDATE sessions SET updated_at = now() WHERE id = '{SESSION}'
                            AND agent_run_id = '{RUN}';
                         UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                            || jsonb_build_object(
                                'daemon_stop_resume_phase', 'finalized',
                                'daemon_stop_resume_finalized_at', now()
                            ), updated_at = now()
                         WHERE id = '{RUN}'"
                    ))
                    .await?;
                assert_eq!(
                    rows(&fixture).await?["run"]["resume_metadata_json"]["daemon_stop_resume_phase"],
                    "finalized"
                );
                assert_eq!(
                    fixture
                        .json(
                            "SELECT resume_metadata_json FROM agent_runs WHERE id = $1",
                            ORIGINAL_RUN,
                        )
                        .await?["daemon_stop_resume_consumed_by_run_id"],
                    RUN
                );
                Ok(Answer::Reply(Value::Null))
            },
        )
        .await?;
        assert_eq!(finalize_requests, 2);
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
        bind_replay_pane(&fixture).await?;

        let first = dead_replay_lifetime(
            &fixture,
            Some(Hold::FirstStep),
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            None,
            REPLAY_GUARD,
        )?;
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

        let next = dead_replay_lifetime(
            &fixture,
            None,
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            None,
            REPLAY_GUARD,
        )?;
        assert_eq!(next.pass().await?, (1, 0), "the next drain settles it");
        assert!(!queued.exists());
        let settled = rows(&fixture).await?;
        assert_eq!(settled["session"]["status"], "expired");
        assert_eq!(settled["run"]["status"], "success");
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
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

#[test]
fn a_busy_live_end_stays_queued_when_the_holder_is_cut_before_commit() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        bind_replay_pane(&fixture).await?;
        let first = Lifetime::new(&fixture, Some(Hold::FirstStep))?;
        let delivery = || {
            hook_delivery(
                &fixture,
                handles(Arc::clone(&fixture.pool), &fixture.homes),
                None,
                &first.deliveries,
            )
            .map(|(_, delivery)| delivery)
        };
        let holder = delivery()?;
        let mut second = delivery()?;
        second.admitted_header = Some(ENVELOPE.into());
        let during = async {
            tokio::time::timeout(PROMPT, first.end.reached.notified())
                .await
                .context("the holder never reached its first step")?;
            let result = tokio::time::timeout(PROMPT, first.door.execute(second)).await?;
            assert!(result.is_err(), "a busy end must not acknowledge the spool");
            assert!(queued.exists());
            assert_eq!(stored_session(&fixture).await?["status"], "active");
            anyhow::Ok(())
        };
        tokio::select! {
            result = during => result?,
            _ = first.door.execute(holder) => anyhow::bail!("the holder returned before the cut"),
        }
        assert!(first.deliveries.runs().is_empty());

        let next = dead_replay(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0));
        assert!(!queued.exists());
        let settled = rows(&fixture).await?;
        assert_eq!(settled["session"]["status"], "expired");
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(next.deliveries.runs(), [uuid(RUN)]);
        assert_eq!(next.pass().await?, (0, 0));
        assert_eq!(rows(&fixture).await?, settled);
        assert_eq!(next.deliveries.runs(), [uuid(RUN)]);
        Ok(())
    })
}

#[test]
fn an_unconfirmed_managed_live_end_leaves_settlement_to_the_inbox_drain() -> anyhow::Result<()> {
    run(async |fixture| {
        let queued = seed_queued_run(&fixture).await?;
        let original = std::fs::read(&queued)?;
        let mut unconfirmed: Value = serde_json::from_slice(&original)?;
        unconfirmed["response_capability"] = Value::Null;
        std::fs::write(&queued, serde_json::to_vec(&unconfirmed)?)?;
        let live = Lifetime::new(&fixture, None)?;
        let (_, mut delivery) = hook_delivery(
            &fixture,
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            None,
            &live.deliveries,
        )?;
        delivery.admitted_header = Some(ENVELOPE.into());
        assert!(
            live.door.execute(delivery).await.is_err(),
            "an unconfirmed keyed end must be refused before settlement"
        );
        let before = rows(&fixture).await?;
        assert_eq!(before["session"]["status"], "active");
        assert_eq!(before["session"]["pending_session_end"], Value::Null);
        assert_eq!(before["run"]["status"], "running");
        assert!(live.deliveries.runs().is_empty());
        assert!(queued.exists());

        std::fs::write(&queued, original)?;
        bind_replay_pane(&fixture).await?;
        let drain = dead_replay(&fixture, None)?;
        assert_eq!(drain.pass().await?, (1, 0));
        assert!(!queued.exists());
        let settled = rows(&fixture).await?;
        assert_eq!(settled["session"]["status"], "expired");
        assert_eq!(settled["session"]["pending_session_end"], Value::Null);
        assert_eq!(settled["task"]["labels"], json!(["retained"]));
        assert_eq!(drain.deliveries.runs(), [uuid(RUN)]);
        Ok(())
    })
}
