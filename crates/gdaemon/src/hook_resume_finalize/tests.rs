use std::time::{Duration, UNIX_EPOCH};

use gobby_agents::runs::{AgentRunRow, RunReadError, RunStatus};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{PoolSettings, Transaction};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_ingress::sessions::managed::{ManagedDisposition, ManagedIdentity, managed_run_gate};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

use super::*;
use crate::lifecycle::worker_ops::tests::{Answer, rig};

const MACHINE: &str = "21000000-0000-4000-8000-0000000000a1";
const CHILD: &str = "21000000-0000-4000-8000-0000000000a2";
const RUN: &str = "21000000-0000-4000-8000-0000000000a3";
const ORIGINAL: &str = "21000000-0000-4000-8000-0000000000a4";

struct RunReader(AgentRunRow);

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
        child_status: None,
        wait_kind: None,
        blocked_on_parent: None,
        last_progress_at: None,
    })
}

async fn gate(
    owner: &dyn ManagedRunOwner,
    supplied_run: &str,
) -> Result<ManagedDisposition, DispatchError> {
    let mut event = HookEvent {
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
    };
    let session = bind_lookup_row(
        &mut event,
        EpochScope::Local,
        MACHINE,
        Some(BindingRow {
            id: CHILD.into(),
            machine_id: Some(MACHINE.into()),
            session_type: "terminal".into(),
            terminal_context: None,
        }),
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

    let finalize = (
        "finalize_resume_handoff".to_owned(),
        json!({
            "original_run_id": ORIGINAL,
            "successor_run_id": RUN,
            "child_session_id": CHILD,
        }),
    );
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
