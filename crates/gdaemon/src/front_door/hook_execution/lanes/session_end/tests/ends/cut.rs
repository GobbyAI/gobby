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
use gobby_ingress::seams::HandlerError;
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

use super::super::super::end_services;
use super::sweep::{Deliveries, hook_door, project_dir, seed_dead_run};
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
    /// In the run's completion, after the status write.
    Decision,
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
            crate::hook_inbox_drain::BARRIER_BUDGET,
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

/// An end cut after its status write is not replayed: its session is terminal, so the fence
/// archives it. The sweep ends the run as a failure and settles its pane. What the end had not
/// reached yet stays, and this row names it (r12).
#[test]
fn an_end_cut_after_its_status_write_is_archived_and_the_sweep_ends_its_run() -> anyhow::Result<()>
{
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        fixture.seed_pane().await?;
        fixture.seed_steps().await?;
        fixture
            .seed_variables(json!({EPIC: "/end-lane/epic"}))
            .await?;
        let label = format!("interactive:planning-in-progress:{SESSION}");
        fixture.seed_task(json!([label, "retained"])).await?;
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
        let queued = spool(&fixture)?;

        let first = Lifetime::new(&fixture, Some(Hold::Decision))?;
        let (pass, cut) = tokio::join!(first.pass(), async {
            tokio::time::timeout(PROMPT, first.end.reached.notified())
                .await
                .context("the end never reached its run's completion")?;
            let cut = rows(&fixture).await?;
            first.stop.settle_ends(None).await;
            anyhow::Ok(cut)
        });
        let cut = cut?;
        assert_eq!(cut["session"]["status"], "expired", "held after the write");
        assert_eq!(cut["run"]["status"], "running");
        assert_eq!(pass?, (0, 1), "a cut end stays queued");
        assert!(queued.exists());
        assert_eq!(rows(&fixture).await?, cut, "a cut end writes nothing more");

        let next = Lifetime::new(&fixture, None)?;
        assert_eq!(next.pass().await?, (1, 0), "the next drain archives it");
        assert!(!queued.exists());
        assert_eq!(quarantined(&fixture)?, [json!("superseded_hook")]);
        assert_eq!(rows(&fixture).await?, cut, "nothing is written twice");
        assert_eq!(next.end.count(""), 0, "the archived end runs no step");
        for lifetime in [&first, &next] {
            assert_eq!(lifetime.deliveries.runs(), Vec::<Uuid>::new());
            assert_eq!(lifetime.end.count("DispatchSummary"), 0);
        }

        assert_eq!(sweep(&fixture).await?, [uuid(RUN)]);
        let swept = rows(&fixture).await?;
        assert_eq!(swept["run"]["status"], "error");
        let reason = swept["run"]["error"].as_str().unwrap_or_default();
        assert_eq!(
            reason.lines().next(),
            Some("terminal session died unexpectedly"),
            "{reason}"
        );
        assert_eq!(swept["session"]["status"], "expired");
        assert_eq!(fixture.pane().await?, json!(["exited", SESSION]));

        // The leftovers. This sweep also keeps the run's worktree and clone; #27295 releases them,
        // so nothing here asserts either.
        assert_eq!(swept["task"]["labels"], json!([label, "retained"]));
        assert_eq!(fixture.steps(SESSION).await?, 1);
        assert_eq!(fixture.variables().await?[EPIC], "/end-lane/epic");
        let lease = fixture
            .json(
                "SELECT to_jsonb(run_id) FROM task_dispatch_mutex WHERE task_id = $1",
                TASK,
            )
            .await?;
        assert_eq!(lease, RUN, "the lease stays until it expires");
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
