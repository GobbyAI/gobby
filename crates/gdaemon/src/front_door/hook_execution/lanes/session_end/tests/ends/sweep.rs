//! RED 5139 item 3 (A5): the session-end completion the unhealthy sweep reaches with no
//! admission, route (c) of sec-23402-5140-item3-c with sec-23402-5140-C3-rows. Each row
//! decides and settles the fixture's run through `complete_dead_run`, with a delivery and a
//! release owner that only record what reaches them.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::termination::{EndedRunOutcome, RunAttempt};
use gobby_core::family::{ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{AdapterExecution, AdmittedDelivery};
use gobby_ingress::envelope::Envelope;
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::pass::Outcome;
use uuid::Uuid;

use super::*;
use crate::front_door::hook_execution::lanes::{LaneHandles, LaneOverrides, complete_dead_run};
use crate::front_door::hook_execution::{HookExecution, RulePass, receipt_store};
use crate::front_door::hook_runtime::policy::UnboundActivation;
use crate::hook_session_end::{RowEndedRun, SessionEndRelease, SessionEndReleases};

/// A run of the fixture's machine that the moved session is bound to instead.
const ANOTHER_RUN: &str = "5e5d0000-0000-4000-8000-0000000000a9";

pub(super) struct AllowEnd(pub(super) Option<Arc<std::sync::atomic::AtomicUsize>>);

impl RuleDriver for AllowEnd {
    fn evaluate<'a>(
        &'a self,
        _: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            if let Some(calls) = &self.0 {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(DriverOutcome {
                response: Default::default(),
                eager_changes: Default::default(),
                staged_effects: Default::default(),
                outcome: Outcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

struct NoAdmission;

impl AdmissionRelease for NoAdmission {
    fn release(&mut self) {}
}

/// The project folder the managed run's hooks name, once [`hook_door`] has made it.
pub(super) fn project_dir(fixture: &Fixture) -> PathBuf {
    fixture.homes.home.join("race-project")
}

/// The door over `handles` and the lanes' `overrides`, handing completions to `deliveries`.
pub(super) fn hook_door(
    fixture: &Fixture,
    handles: LaneHandles,
    overrides: Option<Arc<dyn LaneOverrides>>,
    deliveries: &Arc<Deliveries>,
) -> anyhow::Result<HookExecution> {
    hook_door_with_extensions(fixture, handles, overrides, deliveries, Extensions::new())
}

pub(super) fn hook_door_with_extensions(
    fixture: &Fixture,
    handles: LaneHandles,
    overrides: Option<Arc<dyn LaneOverrides>>,
    deliveries: &Arc<Deliveries>,
    mut extensions: Extensions,
) -> anyhow::Result<HookExecution> {
    let project = project_dir(fixture);
    std::fs::create_dir_all(project.join(".gobby"))?;
    std::fs::write(
        project.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    let (config_publisher, config) = config_channel(handles.config.borrow().clone());
    let publisher = Arc::clone(&handles.publisher);
    if extensions.get::<RulePass>().is_none() {
        extensions.insert(RulePass {
            driver: Arc::new(AllowEnd(None)),
            tools: handles.tools.clone(),
            activation: Arc::new(UnboundActivation),
            composer: None,
        });
    }
    extensions.insert::<Arc<dyn CompletionDelivery>>(deliveries.clone());
    extensions.insert(receipt_store(Arc::clone(&fixture.pool)));
    if overrides.is_some() {
        extensions.insert(Lanes::build(handles.clone(), overrides));
    }
    extensions.insert(handles);
    Ok(HookExecution::new(FamilyContext::new(ContextParts {
        publisher,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&fixture.pool)),
        config,
        home: fixture.homes.home.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })))
}

/// The door over `handles` and the graceful end of the fixture's managed run. `processor` stands
/// in for the lane's own, which has no worker here.
pub(super) fn hook_delivery(
    fixture: &Fixture,
    handles: LaneHandles,
    processor: Option<Arc<Processor>>,
    deliveries: &Arc<Deliveries>,
) -> anyhow::Result<(HookExecution, AdmittedDelivery)> {
    let overrides = processor.map(|own| Arc::new(ProcessorOverride(own)) as Arc<dyn LaneOverrides>);
    let door = hook_door(fixture, handles, overrides, deliveries)?;
    let delivery = AdmittedDelivery {
        envelope: Envelope {
            hook_type: "session-end".into(),
            source: "claude".into(),
            input_data: json!({
                "session_id": "end-lane-live",
                "cwd": project_dir(fixture),
                "machine_id": HUB,
                "hook_event_name": "SessionEnd",
                "reason": "exit",
                "terminal_context": {"gobby_agent_run_id": RUN},
            }),
            critical: false,
            enqueued_at: None,
            response_capability: json!(1),
        },
        admitted_header: None,
        live_decision_id: None,
        platform_session_id: Some(SESSION.into()),
        verified_agent: None,
        key_machine: None,
        agent_run: true,
        replayed: false,
        interaction_authority: None,
        peer: None,
        scope: EpochScope::Local,
        hub: Some(uuid(HUB)),
        deadline: std::time::Instant::now() + Duration::from_secs(15),
        admission: Box::new(NoAdmission),
    };
    Ok((door, delivery))
}

struct ProcessorOverride(Arc<Processor>);

impl LaneOverrides for ProcessorOverride {
    fn processor(&self) -> Option<Arc<Processor>> {
        Some(Arc::clone(&self.0))
    }
}

#[derive(Default)]
pub(super) struct Deliveries(Mutex<Vec<CompletionHandoff>>);

impl CompletionDelivery for Deliveries {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        self.0.lock().expect("deliveries").push(handoff);
        Box::pin(async { Ok(()) })
    }
}

impl Deliveries {
    pub(super) fn handoffs(&self) -> Vec<CompletionHandoff> {
        self.0.lock().expect("deliveries").clone()
    }

    /// The run of each hand-off, in order.
    pub(super) fn runs(&self) -> Vec<Uuid> {
        self.0
            .lock()
            .expect("deliveries")
            .iter()
            .map(|handoff| match handoff {
                CompletionHandoff::Existing { run_id, .. }
                | CompletionHandoff::Composed { run_id, .. } => *run_id,
            })
            .collect()
    }
}

#[derive(Default)]
struct Releases(Mutex<Vec<SessionEndRelease>>);

impl SessionEndReleases for Releases {
    fn release(&self, request: SessionEndRelease) -> BoxFut<'_, anyhow::Result<()>> {
        self.0.lock().expect("releases").push(request);
        Box::pin(async { Ok(()) })
    }
}

impl Releases {
    fn seen(&self) -> Vec<SessionEndRelease> {
        self.0.lock().expect("releases").clone()
    }
}

/// The fixture's run, started five minutes ago, with the activity that completes it.
pub(super) async fn seed_dead_run(fixture: &Fixture) -> anyhow::Result<()> {
    fixture.seed_run().await?;
    // This hub owns the fixture's transcript only once its home names the hub's machine.
    std::fs::write(fixture.homes.home.join("machine_id"), HUB)?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET started_at = now() - interval '5 minutes'
             WHERE id = '{RUN}';
             UPDATE sessions SET tool_call_count = 3, turn_count = 2, summary_markdown = 'done'
             WHERE id = '{SESSION}'"
        ))
        .await
}

/// The run row's own attempt, as the sweep reads it.
async fn read_run(fixture: &Fixture) -> anyhow::Result<RowEndedRun> {
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT terminal_id, started_at FROM agent_runs WHERE id = $1",
            &[&uuid(RUN)],
        )
        .await?;
    Ok(RowEndedRun {
        run_id: uuid(RUN),
        session_id: uuid(SESSION),
        attempt: RunAttempt {
            terminal_id: row.try_get::<_, Option<Uuid>>(0)?,
            started_at: row.try_get::<_, Option<SystemTime>>(1)?,
        },
    })
}

/// The whole run row, to prove a call left it byte-identical.
async fn run_row(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json("SELECT to_jsonb(r) FROM agent_runs AS r WHERE id = $1", RUN)
        .await
}

async fn complete(
    fixture: &Fixture,
    run: RowEndedRun,
    deliveries: &Deliveries,
    releases: &Releases,
) -> anyhow::Result<EndedRunOutcome> {
    let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
    let status: StatusSink = Arc::new(|_| {});
    complete_dead_run(&handles, deliveries, status, run, scope(), 0, releases).await
}

fn owner() -> WakeBinding<'static> {
    WakeBinding {
        session: uuid(SESSION),
        scope: scope(),
        source: "claude",
        external_id: "end-lane-live",
    }
}

/// Also the lead's row: the completion runs while the door admits no run.
#[test]
fn a_dead_run_completes_while_the_door_admits_none() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        let admitted = fixture
            .lanes
            .end_services()
            .admit_run(owner())
            .await
            .map_err(|error| anyhow::anyhow!("admit_run refused: {error:?}"))?;
        assert!(admitted.is_none(), "the door admits no run");
        let run = read_run(&fixture).await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());

        let outcome = complete(&fixture, run, &deliveries, &releases).await?;

        assert_eq!(
            outcome,
            EndedRunOutcome::Terminated {
                status: RunStatus::Success
            }
        );
        let row = run_row(&fixture).await?;
        assert_eq!(row["status"], "success");
        assert_eq!(row["result"], "done");
        assert_eq!(deliveries.runs(), [uuid(RUN)], "one hand-off, for the run");
        let (run_id, session_id) = (uuid(RUN), uuid(SESSION));
        assert_eq!(
            releases.seen(),
            [
                SessionEndRelease::Worktrees { session_id },
                SessionEndRelease::RunClone { run_id },
                SessionEndRelease::DispatchMutex { run_id },
                SessionEndRelease::SpawnLeaseMarker { run_id },
                SessionEndRelease::StepInstances { session_id },
                SessionEndRelease::Sandbox { run_id },
            ]
        );
        Ok(())
    })
}

#[test]
fn native_session_end_racing_the_run_sweep_settles_once() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}'"
            ))
            .await?;
        let ended = Arc::new(Deliveries::default());
        let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        let (door, delivery) = hook_delivery(&fixture, handles, None, &ended)?;
        let attempt = read_run(&fixture).await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());
        let (hook, sweep) = tokio::join!(
            door.execute(delivery),
            complete(&fixture, attempt, &deliveries, &releases),
        );
        hook.map_err(|error| anyhow::anyhow!("racing end refused: {error:?}"))?;
        match sweep? {
            EndedRunOutcome::Terminated { .. } => {
                assert_eq!(deliveries.runs(), [uuid(RUN)]);
                assert_eq!(releases.seen().len(), 6);
            }
            EndedRunOutcome::AlreadyTerminal { .. } => {
                assert!(deliveries.runs().is_empty());
                assert!(releases.seen().is_empty());
            }
            other => anyhow::bail!("racing sweep did not settle or observe the run: {other:?}"),
        }
        assert_eq!(
            ended.runs(),
            [uuid(RUN)],
            "an admitted end hands its run off once, whoever settled it"
        );
        let settled = run_row(&fixture).await?;
        assert!(settled["completed_at"].is_string());
        let previously_delivered = deliveries.runs();
        let previously_released = releases.seen();
        let again = complete(&fixture, read_run(&fixture).await?, &deliveries, &releases).await?;
        assert!(matches!(again, EndedRunOutcome::AlreadyTerminal { .. }));
        assert_eq!(run_row(&fixture).await?, settled);
        assert_eq!(deliveries.runs(), previously_delivered);
        assert_eq!(releases.seen(), previously_released);
        Ok(())
    })
}

/// C3 row 1a: another owner settled the run after the sweep read it. It is not settled
/// again, it is not handed off (the owner that settled it owns delivery), and unlike the
/// admitted end no release step runs.
#[test]
fn a_run_another_owner_settled_after_the_read_is_left_with_no_release() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        let run = read_run(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'error', result = 'settled elsewhere'
                 WHERE id = '{RUN}'"
            ))
            .await?;
        let before = run_row(&fixture).await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());

        let outcome = complete(&fixture, run, &deliveries, &releases).await?;

        assert_eq!(
            outcome,
            EndedRunOutcome::AlreadyTerminal {
                status: RunStatus::Error
            }
        );
        assert_eq!(run_row(&fixture).await?, before);
        assert_eq!(deliveries.runs(), Vec::<Uuid>::new());
        assert_eq!(releases.seen(), Vec::<SessionEndRelease>::new());
        Ok(())
    })
}

/// C3 row 1b: the run was revived under a new attempt after the read, with its ids and the
/// passed attempt held fixed. The live run is left byte-identical, with no hand-off and no
/// release step.
#[test]
fn a_run_revived_under_a_new_attempt_after_the_read_is_untouched() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        let run = read_run(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'running', started_at = now()
                 WHERE id = '{RUN}'"
            ))
            .await?;
        let before = run_row(&fixture).await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());

        let outcome = complete(&fixture, run, &deliveries, &releases).await?;

        assert_eq!(outcome, EndedRunOutcome::AttemptChanged);
        assert_eq!(run_row(&fixture).await?, before);
        assert_eq!(deliveries.runs(), Vec::<Uuid>::new());
        assert_eq!(releases.seen(), Vec::<SessionEndRelease>::new());
        Ok(())
    })
}

/// 1b's matched control: the same rewrite of the run row with its attempt left as read
/// settles the run, so the attempt alone decides.
#[test]
fn a_run_rewritten_at_the_same_attempt_is_settled() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        let run = read_run(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET status = 'running' WHERE id = '{RUN}'"
            ))
            .await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());

        let outcome = complete(&fixture, run, &deliveries, &releases).await?;

        assert_eq!(
            outcome,
            EndedRunOutcome::Terminated {
                status: RunStatus::Success
            }
        );
        assert_eq!(deliveries.runs(), [uuid(RUN)]);
        Ok(())
    })
}

/// C3 row 2: the session is bound to another run by the time the run is locked.
#[test]
fn a_session_bound_to_another_run_is_left_with_no_release() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        let run = read_run(&fixture).await?;
        fixture
            .sql(&format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                     status)
                 VALUES ('{ANOTHER_RUN}', '{HUB}', '{OTHER}', 'fixture', '', 'running');
                 UPDATE sessions SET agent_run_id = '{ANOTHER_RUN}' WHERE id = '{SESSION}'"
            ))
            .await?;
        let before = run_row(&fixture).await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());

        let outcome = complete(&fixture, run, &deliveries, &releases).await?;

        assert_eq!(outcome, EndedRunOutcome::SessionNotBound);
        assert_eq!(run_row(&fixture).await?, before);
        assert_eq!(deliveries.runs(), Vec::<Uuid>::new());
        assert_eq!(releases.seen(), Vec::<SessionEndRelease>::new());
        Ok(())
    })
}

/// A run that cannot be decided ends nothing: its step snapshot is corrupt.
#[test]
fn an_undecidable_run_is_an_error_and_ends_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        fixture
            .sql(&format!(
                "INSERT INTO agent_step_instances
                     (id, session_id, agent_name, current_step, snapshot_json)
                 VALUES (gen_random_uuid(), '{SESSION}', 'end-lane-fixture', 'polish',
                     '{{\"steps\": 7}}'::jsonb)"
            ))
            .await?;
        let run = read_run(&fixture).await?;
        let before = run_row(&fixture).await?;
        let (deliveries, releases) = (Deliveries::default(), Releases::default());

        let result = complete(&fixture, run, &deliveries, &releases).await;

        assert!(result.is_err(), "an undecided run is an error: {result:?}");
        assert_eq!(run_row(&fixture).await?, before);
        assert_eq!(deliveries.runs(), Vec::<Uuid>::new());
        assert_eq!(releases.seen(), Vec::<SessionEndRelease>::new());
        Ok(())
    })
}
