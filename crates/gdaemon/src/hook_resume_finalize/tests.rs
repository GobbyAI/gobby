use std::{
    sync::Mutex,
    time::{Duration, UNIX_EPOCH},
};

use gobby_agents::runs::{AgentRunRow, RunReadError, RunStatus, store::HubRuns};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{PoolSettings, Transaction};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::{
    pipeline::ordering::SessionPreparation,
    sessions::{
        coordinator::{SessionCoordinator, StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingOrigin, BindingRow, BoundSession, TerminalChecks, bind_lookup_row},
        managed::{ManagedDisposition, ManagedIdentity, managed_run_gate},
        preparation::{
            CoordinatedPreparation, PreparationEffect, PreparationOwner, SelectedSession,
            Selection, SessionCandidate,
        },
    },
};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::{
    engine::tool_class::ToolClassPolicy,
    event::{HookEvent, HookEventType, HookResponse, SessionSource},
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

use super::*;
use crate::lifecycle::worker_ops::tests::{
    Answer, FakeWorker, Loss, call_around_loss, leased_pool, rig,
};

const MACHINE: &str = "21000000-0000-4000-8000-0000000000a1";
const CHILD: &str = "21000000-0000-4000-8000-0000000000a2";
const RUN: &str = "21000000-0000-4000-8000-0000000000a3";
const ORIGINAL: &str = "21000000-0000-4000-8000-0000000000a4";

struct RunReader(AgentRunRow);

pub(crate) async fn finalize_for_worker_test<C: WorkerChannel + Send + 'static>(
    pool: &Pool,
    worker: &WorkerOps<C>,
) -> Result<(), FinalizationFailure> {
    let runs = run(None);
    ManagedResumeOwner::new(pool, &runs, worker)
        .finalize_resume(ORIGINAL, RUN, CHILD)
        .await
}

pub(crate) async fn seed_resume_worker_test(pool: &Pool) -> anyhow::Result<Uuid> {
    seed_provisional_run(pool).await?;
    Ok(Uuid::parse_str(CHILD)?)
}

impl RunRowRead for RunReader {
    fn run_row<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async move { Ok((self.0.id == run_id).then(|| self.0.clone())) })
    }
}

fn run(metadata: Option<Value>) -> RunReader {
    RunReader(AgentRunRow {
        id: Uuid::parse_str(RUN).unwrap(),
        parent_session_id: Uuid::nil(),
        machine_id: Uuid::parse_str(MACHINE).unwrap(),
        provider: "codex".into(),
        prompt: String::new(),
        status: RunStatus::Running,
        created_at: UNIX_EPOCH,
        updated_at: UNIX_EPOCH,
        child_session_id: Some(Uuid::parse_str(CHILD).unwrap()),
        claimed_session_id: None,
        workflow_name: None,
        agent_name: None,
        model: None,
        requested_reasoning_effort: None,
        effective_reasoning_effort: None,
        reasoning_required: false,
        reasoning_status: String::new(),
        reasoning_message: None,
        result: None,
        error: None,
        tool_calls_count: 0,
        turns_used: 0,
        started_at: None,
        completed_at: None,
        sdk_session_id: None,
        continuation_prompt: None,
        task_id: None,
        pid: None,
        terminal_id: None,
        worktree_id: None,
        clone_id: None,
        timeout_seconds: None,
        terminal_reason: None,
        resume_metadata_json: metadata,
        capture_id: None,
        capture_revision: 0,
        pending_terminal_action: None,
        pending_terminal_reason: None,
        termination_requested_at: None,
    })
}

fn terminal_event(supplied_run: &str) -> HookEvent {
    HookEvent {
        event_type: HookEventType::SessionEnd,
        session_id: "provider".into(),
        source: SessionSource::Codex,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: Some(MACHINE.into()),
        data: [(
            "terminal_context".into(),
            json!({"gobby_agent_run_id": supplied_run}),
        )]
        .into_iter()
        .collect(),
        metadata: Default::default(),
        cwd: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        lifecycle: Default::default(),
    }
}

fn child_row() -> BindingRow {
    BindingRow {
        id: CHILD.into(),
        machine_id: Some(MACHINE.into()),
        project_id: "21000000-0000-4000-8000-0000000000b1".into(),
        source: "claude".into(),
        external_id: "fixture".into(),
        session_type: "terminal".into(),
        terminal_context: None,
    }
}

async fn gate(
    owner: &dyn ManagedRunOwner,
    supplied_run: &str,
) -> Result<ManagedDisposition, DispatchError> {
    let mut event = terminal_event(supplied_run);
    let session = bind_lookup_row(
        &mut event,
        EpochScope::Local,
        MACHINE,
        Some(child_row()),
        BindingOrigin::Ordinary,
    )
    .unwrap();
    managed_run_gate(
        &event,
        Some(ManagedIdentity {
            session: &session,
            expected_run_id: RUN,
        }),
        owner,
    )
    .await
}

struct PreparationFixture<'a> {
    worker: &'a FakeWorker,
    effects: Mutex<Vec<(PreparationEffect, usize)>>,
}

impl StartupRegistration for PreparationFixture<'_> {
    fn read_mark<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        unreachable!("bound terminal preparation reads no startup mark")
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        unreachable!("bound terminal preparation registers no session")
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        unreachable!("bound terminal preparation deletes no startup mark")
    }
}

impl PreparationOwner for PreparationFixture<'_> {
    fn select<'a>(
        &'a self,
        _event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        assert_eq!(scope, EpochScope::Local);
        assert!(matches!(how, Selection::PlatformId(CHILD)));
        Box::pin(async {
            Ok(SelectedSession::Candidate(SessionCandidate {
                row: child_row(),
                expected_run_id: Some(RUN.into()),
            }))
        })
    }

    fn effect<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        assert_eq!(scope, EpochScope::Local);
        assert_eq!(session.expect("admitted child binding").row().id, CHILD);
        self.effects
            .lock()
            .unwrap()
            .push((effect, self.worker.frames().len()));
        Box::pin(async { Ok(None) })
    }

    fn reconcile<'a>(&'a self, _event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        unreachable!("terminal preparation does not dispatch reconciliation")
    }

    fn tool_classes<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        unreachable!("terminal preparation reads no tool policy")
    }
}

impl TerminalChecks for PreparationFixture<'_> {
    fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool> {
        assert_eq!(row.id, CHILD);
        Box::pin(async { true })
    }

    fn sender_belongs_to_seat<'a>(
        &'a self,
        _event: &'a HookEvent,
        row: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        assert_eq!(row.id, CHILD);
        Box::pin(async { true })
    }
}

async fn seed_provisional_run(pool: &Pool) -> anyhow::Result<()> {
    let user = Uuid::new_v4();
    let project = Uuid::new_v4();
    let parent = Uuid::new_v4();
    let machine = Uuid::parse_str(MACHINE)?;
    let child = Uuid::parse_str(CHILD)?;
    let run = Uuid::parse_str(RUN)?;
    let metadata = json!({
        "daemon_stop_resume_phase": "runtime_persisted",
        "resumed_from_run_id": ORIGINAL,
    });
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'resume@example.invalid', 'Fixture', 'unused')",
            &[&user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'resume-fixture')",
            &[&project],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ($1, 'parent-fixture', $3, 'codex', $4),
                    ($2, 'child-fixture', $3, 'codex', $4)",
            &[&parent, &child, &machine, &project],
        )
        .await?;
    client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, status, prompt, resume_metadata_json)
             VALUES ($1, $2, $3, $4, 'codex', 'running', 'fixture', $5)",
            &[&run, &machine, &parent, &child, &metadata],
        )
        .await?;
    Ok(())
}

async fn assert_preparation(pool: &Pool) {
    use PreparationEffect::{BackfillTerminal, EnrichTaskContext, ReviveExpired, SettleReceipts};

    let worker_rig = rig([
        Answer::Reply(Value::Null),
        Answer::Error("op_failed", "fixture failure"),
    ]);
    let (_current, attached) = watch::channel(Some(worker_rig.ops.clone()));
    let worker = WorkerOps::new(attached);
    let managed = ManagedResumeOwner::new(pool, &HubRuns, &worker);
    let fixture = PreparationFixture {
        worker: &worker_rig.worker,
        effects: Mutex::default(),
    };
    let coordinator = SessionCoordinator::default();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: MACHINE,
        owner: &fixture,
        terminal: &fixture,
        managed: &managed,
        refs: None,
    };
    let mut admitted = terminal_event(RUN);
    admitted
        .metadata
        .insert("_platform_session_id".into(), json!(CHILD));
    let mut retry = admitted.clone();
    assert!(
        preparation
            .prepare(
                &mut admitted,
                EpochScope::Local,
                None,
                std::time::Instant::now(),
                &mut None
            )
            .await
            .expect("admitted provisional session prepares")
            .is_none()
    );
    assert_eq!(admitted.metadata["_platform_session_id"], CHILD);
    let Err(DispatchError::ManagedRunRetryable { reason }) = preparation
        .prepare(
            &mut retry,
            EpochScope::Local,
            None,
            std::time::Instant::now(),
            &mut None,
        )
        .await
    else {
        panic!("worker refusal must make preparation retryable");
    };
    assert_eq!(reason, "provisional resume finalization failed: op_failed");
    assert_eq!(
        *fixture.effects.lock().unwrap(),
        [
            (EnrichTaskContext, 0),
            (BackfillTerminal, 1),
            (ReviveExpired, 1),
            (SettleReceipts, 1),
            (EnrichTaskContext, 1),
        ]
    );
    assert_eq!(
        worker_rig.worker.frames(),
        [finalize_frame(), finalize_frame()]
    );
}

fn finalize_frame() -> (String, Value) {
    (
        "finalize_resume_handoff".into(),
        json!({
            "original_run_id": ORIGINAL,
            "successor_run_id": RUN,
            "child_session_id": CHILD,
        }),
    )
}

#[test]
fn d78_only_finalizes_matching_provisional_runs_and_retries_worker_failures() -> anyhow::Result<()>
{
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let (frames, outcomes, deadline) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-resume-finalize-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let worker_rig = rig([
                Answer::Reply(Value::Null),
                Answer::Error("op_failed", "fixture failure"),
            ]);
            let (_current, attached) = watch::channel(Some(worker_rig.ops.clone()));
            let worker = WorkerOps::new(attached);
            let durable = run(None);
            let provisional = |phase| {
                run(Some(json!({
                    "daemon_stop_resume_phase": phase,
                    "resumed_from_run_id": ORIGINAL,
                })))
            };
            let launch_requested = provisional("launch_requested");
            let runtime_persisted = provisional("runtime_persisted");
            let durable = ManagedResumeOwner::new(&pool, &durable, &worker);
            let owner = ManagedResumeOwner::new(&pool, &launch_requested, &worker);

            let skipped = gate(&owner, ORIGINAL).await;
            let unchanged = gate(&durable, RUN).await;
            let before_resume = worker_rig.worker.frames();
            let finalized = gate(&owner, RUN).await;
            let after_resume = worker_rig.worker.frames();
            let persisted_owner = ManagedResumeOwner::new(&pool, &runtime_persisted, &worker);
            let failed = gate(&persisted_owner, RUN).await;
            let after_failure = worker_rig.worker.frames();

            seed_provisional_run(&pool).await?;
            assert_preparation(&pool).await;
            assert_hub_run_metadata(&pool).await?;

            let timeout_rig = rig([Answer::Wedged]);
            let (_current, attached) = watch::channel(Some(timeout_rig.ops.clone()));
            let worker = WorkerOps::new(attached);
            let owner = ManagedResumeOwner::new(&pool, &launch_requested, &worker);
            tokio::time::pause();
            let started = Instant::now();
            let timeout = owner.finalize_resume(ORIGINAL, RUN, CHILD).await;
            Ok::<_, anyhow::Error>((
                [before_resume, after_resume, after_failure],
                [skipped, unchanged, finalized, failed],
                (timeout, started.elapsed(), timeout_rig.worker.frames()),
            ))
        })?;
    database.teardown()?;

    let finalize = finalize_frame();
    assert_eq!(
        frames,
        [
            vec![],
            vec![finalize.clone()],
            vec![finalize.clone(), finalize.clone()],
        ],
    );
    let [skipped, unchanged, finalized, failed] = outcomes;
    assert_eq!(skipped, Ok(ManagedDisposition::SkipStale));
    assert_eq!(unchanged, Ok(ManagedDisposition::ContinueManaged));
    assert_eq!(finalized, Ok(ManagedDisposition::ContinueManaged));
    assert!(matches!(
        failed,
        Err(DispatchError::ManagedRunRetryable { .. })
    ));
    let (timeout, elapsed, timeout_frames) = deadline;
    assert!(timeout.is_err());
    let deadline = Duration::from_secs(5);
    let last_tick = deadline + Duration::from_millis(1);
    assert!(
        (deadline..=last_tick).contains(&elapsed),
        "timeout elapsed {elapsed:?}"
    );
    assert_eq!(timeout_frames, vec![finalize]);
    Ok(())
}

async fn assert_hub_run_metadata(pool: &Pool) -> anyhow::Result<()> {
    let worker_rig = rig([Answer::Reply(Value::Null), Answer::Reply(Value::Null)]);
    let (_current, attached) = watch::channel(Some(worker_rig.ops.clone()));
    let worker = WorkerOps::new(attached);
    let managed = ManagedResumeOwner::new(pool, &HubRuns, &worker);
    let run_id = Uuid::parse_str(RUN)?;
    let client = pool.get().await?;

    for phase in ["runtime_persisted", "launch_requested"] {
        let metadata = json!({
            "daemon_stop_resume_phase": phase,
            "resumed_from_run_id": ORIGINAL,
        });
        client
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                &[&run_id, &metadata],
            )
            .await?;
        assert_eq!(
            gate(&managed, RUN).await,
            Ok(ManagedDisposition::ContinueManaged),
            "the stored run's {phase} phase must finalize"
        );
    }

    for metadata in [
        json!({"daemon_stop_resume_phase": "launch_requested"}),
        json!({
            "daemon_stop_resume_phase": "runtime_persisted",
            "resumed_from_run_id": "malformed"
        }),
    ] {
        client
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                &[&run_id, &metadata],
            )
            .await?;
        assert_eq!(
            gate(&managed, RUN).await,
            Err(DispatchError::ManagedRunRetryable {
                reason: "provisional resume is missing its original run identity".into()
            })
        );
    }
    assert_eq!(
        worker_rig.worker.frames(),
        [finalize_frame(), finalize_frame()]
    );
    Ok(())
}

/// The gate answers a refused finalization as retryable, and the run stays provisional.
#[tokio::test(start_paused = true)]
async fn a_resume_is_not_finalized_after_the_lease_is_lost() {
    let provisional = run(Some(json!({
        "daemon_stop_resume_phase": "launch_requested",
        "resumed_from_run_id": ORIGINAL,
    })));
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([Answer::Held(Value::Null), Answer::Reply(Value::Null)]);
        let (pool, fence) = leased_pool();
        let worker = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
        let owner = ManagedResumeOwner::new(&pool, &provisional, &worker);

        let call = owner.finalize_resume(ORIGINAL, RUN, CHILD);
        let (finalized, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

        if loss.is_none() {
            assert!(finalized.is_ok());
            assert_eq!(sent, [FINALIZE_OP]);
        } else {
            assert_eq!(sent, Vec::<String>::new(), "{loss:?}");
            let refused = finalized.expect_err("a lost lease refuses the finalization");
            assert_eq!(refused.error_class, "worker_unavailable", "{loss:?}");
        }
    }
}
