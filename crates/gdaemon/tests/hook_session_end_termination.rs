use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use gobby_agents::release::SandboxRetention;
use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::termination::{
    EndedRunAction, EndedRunOutcome, EndedSessionRun, SandboxViolations,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::hook_session_end::{
    OwnerScopedSessionEndStatus, OwnerSessionEndReleases, ReapedSessionEndSandbox,
    ScopedSessionEndStatus, SessionEndRelease, SessionEndReleases, SessionEndSandboxReaping,
    SessionEndSandboxRequest, SessionEndScope, SessionEndTermination,
    terminate_admitted_session_end, terminate_session_end, write_admitted_session_end_status,
};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        lookup::{BindingOrigin, BindingRow, BoundSession, bind_lookup_row},
        managed::{
            AdmittedSessionEndRun, FinalizationFailure, ManagedIdentity, ManagedRunOwner,
            ManagedRunState, admit_session_end_run,
        },
    },
};
use gobby_sessions::{
    end_status::{EndDisposition, EndStatusOutcome},
    events::StatusEffects,
    mutate::StatusSink,
};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

const DEPLOYMENT: &str = "session-end-binding";

struct NoCompletion;

impl CompletionDelivery for NoCompletion {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        panic!("a missing run must not deliver completion");
    }
}

#[test]
fn dormant_session_end_preserves_missing_run_outcome() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    connect_readwrite_without_grant(database.url())?.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'synthetic')",
        &[&DEPLOYMENT],
    )?;
    let request = EndedSessionRun {
        run_id: Uuid::from_u128(401),
        session_id: Uuid::from_u128(301),
        action: EndedRunAction::Complete,
        result: None,
        tool_calls_count: 0,
        turns_used: 0,
        sandbox_violations: None,
        held_terminals: &[],
    };
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-session-end-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(DEPLOYMENT, 1));
            Ok::<_, anyhow::Error>(
                terminate_session_end(&pool, &NoCompletion, Arc::new(|_| {}), &request).await,
            )
        });
    database.teardown()?;
    let outcome = outcome?;
    assert!(
        matches!(outcome, Ok(EndedRunOutcome::NotFound)),
        "expected Ok(NotFound), got {outcome:?}"
    );
    Ok(())
}

const MACHINE: &str = "60000000-0000-0000-0000-000000000001";
const PARENT: Uuid = Uuid::from_u128(301);
const ENDED: Uuid = Uuid::from_u128(302);
const ADMITTED: Uuid = Uuid::from_u128(401);
const REPLACEMENT: Uuid = Uuid::from_u128(402);
const CLONE: Uuid = Uuid::from_u128(403);
const RETAINED_LOG: &str = "sandbox-retention/fixture/violations.log";

#[derive(Default)]
struct SandboxReaping(Mutex<Vec<SessionEndSandboxRequest>>);

impl SessionEndSandboxReaping for SandboxReaping {
    fn reap(
        &self,
        request: SessionEndSandboxRequest,
    ) -> BoxFut<'_, anyhow::Result<ReapedSessionEndSandbox>> {
        Box::pin(async move {
            self.0.lock().unwrap().push(request);
            Ok(ReapedSessionEndSandbox {
                retained: SandboxRetention {
                    violation_path: Some(RETAINED_LOG.to_owned()),
                    settings_path: None,
                },
                violations: Some(SandboxViolations {
                    count: 3,
                    truncated: true,
                }),
            })
        })
    }
}

struct DurableRun;

impl ManagedRunOwner for DurableRun {
    fn read_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(run_id, ADMITTED.to_string());
            Ok(Some(ManagedRunState::Durable))
        })
    }

    fn finalize_resume<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>> {
        panic!("the admitted run is durable")
    }
}

#[derive(Default)]
struct SessionEndEffects {
    completions: Mutex<Vec<CompletionHandoff>>,
    releases: Mutex<Vec<SessionEndRelease>>,
    fail_release: Option<SessionEndRelease>,
}

impl CompletionDelivery for SessionEndEffects {
    fn deliver_completion(
        &self,
        value: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            self.completions.lock().unwrap().push(value);
            Ok(())
        })
    }
}

impl SessionEndReleases for SessionEndEffects {
    fn release(&self, request: SessionEndRelease) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            assert_eq!(self.completions.lock().unwrap().len(), 1);
            self.releases.lock().unwrap().push(request);
            anyhow::ensure!(
                self.fail_release != Some(request),
                "synthetic owner refusal"
            );
            Ok(())
        })
    }
}

fn bind_session_end(supplied_run_id: Option<Uuid>) -> anyhow::Result<(HookEvent, BoundSession)> {
    let mut event = HookEvent {
        event_type: HookEventType::SessionEnd,
        session_id: "ended".into(),
        source: SessionSource::Codex,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: Some(MACHINE.into()),
        data: Default::default(),
        metadata: Default::default(),
        cwd: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        lifecycle: Default::default(),
    };
    if let Some(run_id) = supplied_run_id {
        event.data.insert(
            "terminal_context".into(),
            json!({"gobby_agent_run_id": run_id}),
        );
    }
    let bound = bind_lookup_row(
        &mut event,
        EpochScope::Local,
        MACHINE,
        Some(BindingRow {
            id: ENDED.to_string(),
            machine_id: Some(MACHINE.into()),
            project_id: "21000000-0000-4000-8000-0000000000b1".into(),
            source: "claude".into(),
            external_id: "fixture".into(),
            session_type: "terminal".into(),
            terminal_context: None,
        }),
        BindingOrigin::Ordinary,
    )
    .context("fixture session must bind")?;
    Ok((event, bound))
}

async fn admit(supplied_run_id: Uuid) -> anyhow::Result<Option<AdmittedSessionEndRun>> {
    let (event, bound) = bind_session_end(Some(supplied_run_id))?;
    Ok(admit_session_end_run(
        &event,
        Some(ManagedIdentity {
            session: &bound,
            expected_run_id: &ADMITTED.to_string(),
        }),
        &DurableRun,
    )
    .await?)
}

fn seed_runs(database_url: &str) -> anyhow::Result<()> {
    let owner = Uuid::new_v4();
    let project = Uuid::new_v4();
    let mut client = connect_readwrite_without_grant(database_url)?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
            VALUES ('{owner}', 'hook-end@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
            VALUES ('{MACHINE}', 'ended-hook', '{owner}');
         INSERT INTO projects (id, name) VALUES ('{project}', 'ended-hook');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
            VALUES ('{PARENT}', 'parent', '{MACHINE}', 'codex', '{project}', 1, 'active'),
                   ('{ENDED}', 'ended', '{MACHINE}', 'codex', '{project}', 2, 'active');
         INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
            VALUES ('{ADMITTED}', '{MACHINE}', '{PARENT}', '{ENDED}', 'fixture', '', 'queued'),
                   ('{REPLACEMENT}', '{MACHINE}', '{PARENT}', '{ENDED}', 'fixture', '', 'running');
         UPDATE sessions SET agent_run_id = '{ADMITTED}' WHERE id = '{ENDED}';
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
            VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
    ))?;
    Ok(())
}

async fn end_run(
    database_url: &str,
    effects: &SessionEndEffects,
    admission: AdmittedSessionEndRun,
) -> anyhow::Result<EndedRunOutcome> {
    let pool = Pool::build(
        database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-session-end-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    Ok(terminate_admitted_session_end(
        &pool,
        effects,
        Arc::new(|_| {}),
        admission,
        SessionEndTermination {
            action: EndedRunAction::Complete,
            result: None,
            tool_calls_count: 0,
            turns_used: 0,
            sandbox_violations: None,
            held_terminals: &[],
        },
        effects,
    )
    .await?)
}

#[test]
fn dormant_session_end_refuses_the_replacement_run_after_admission() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    seed_runs(database.url())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let admission = runtime
        .block_on(admit(ADMITTED))?
        .context("exact admission")?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
        &[&REPLACEMENT, &ENDED],
    )?;
    let effects = SessionEndEffects::default();
    let outcome = runtime.block_on(end_run(database.url(), &effects, admission));
    let replacement_status: String = client
        .query_one(
            "SELECT status FROM agent_runs WHERE id = $1",
            &[&REPLACEMENT],
        )?
        .get(0);
    drop(client);
    database.teardown()?;
    assert_eq!(outcome?, EndedRunOutcome::SessionNotBound);
    assert_eq!(replacement_status, "running");
    assert!(effects.completions.into_inner().unwrap().is_empty());
    assert!(effects.releases.into_inner().unwrap().is_empty());
    Ok(())
}

#[test]
fn dormant_session_end_hands_off_the_admitted_queued_run() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    seed_runs(database.url())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let admission = runtime
        .block_on(admit(ADMITTED))?
        .context("exact admission")?;
    let effects = SessionEndEffects::default();
    let outcome = runtime.block_on(end_run(database.url(), &effects, admission));
    database.teardown()?;
    assert_eq!(
        outcome?,
        EndedRunOutcome::AlreadyTerminal {
            status: RunStatus::Queued
        }
    );
    assert!(matches!(
        &effects.completions.into_inner().unwrap()[..],
        [CompletionHandoff::Composed { run_id, result: Some(result), .. }]
            if *run_id == ADMITTED && result.run_id == ADMITTED && result.status == "queued"
    ));
    assert_eq!(
        effects.releases.into_inner().unwrap(),
        [
            SessionEndRelease::Worktrees { session_id: ENDED },
            SessionEndRelease::Sandbox { run_id: ADMITTED },
        ]
    );
    Ok(())
}

#[test]
fn dormant_session_end_continues_ordered_releases_after_owner_failure() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    seed_runs(database.url())?;
    connect_readwrite_without_grant(database.url())?.execute(
        "UPDATE agent_runs SET status = 'running' WHERE id = $1",
        &[&ADMITTED],
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let admission = runtime
        .block_on(admit(ADMITTED))?
        .context("exact admission")?;
    let effects = SessionEndEffects {
        fail_release: Some(SessionEndRelease::DispatchMutex { run_id: ADMITTED }),
        ..SessionEndEffects::default()
    };
    let outcome = runtime.block_on(end_run(database.url(), &effects, admission));
    database.teardown()?;
    assert_eq!(
        outcome?,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    );
    assert_eq!(
        effects.releases.into_inner().unwrap(),
        [
            SessionEndRelease::Worktrees { session_id: ENDED },
            SessionEndRelease::RunClone { run_id: ADMITTED },
            SessionEndRelease::DispatchMutex { run_id: ADMITTED },
            SessionEndRelease::SpawnLeaseMarker { run_id: ADMITTED },
            SessionEndRelease::StepInstances { session_id: ENDED },
            SessionEndRelease::Sandbox { run_id: ADMITTED },
        ]
    );
    Ok(())
}

#[tokio::test]
async fn dormant_session_end_does_not_issue_identity_for_a_stale_delivery() -> anyhow::Result<()> {
    assert!(admit(REPLACEMENT).await?.is_none());
    Ok(())
}

fn seed_release_owners(admin: &mut postgres::Client, project: Uuid) -> anyhow::Result<()> {
    let task = Uuid::from_u128(404);
    admin.batch_execute(&format!(
        "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, agent_session_id)
         VALUES (gen_random_uuid(), '{project}', '{MACHINE}', 'fixture-worktree', '{ENDED}');
         INSERT INTO clones (id, project_id, machine_id, clone_path, agent_session_id)
         VALUES ('{CLONE}', '{project}', '{MACHINE}', 'fixture-clone', '{ENDED}');
         INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{task}', '{project}', 'Fixture release task', 31);
         INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id, action_kind)
         VALUES ('{task}', now() + interval '1 hour', 'fixture-holder', '{ADMITTED}', 'spawn');
         INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
         VALUES (gen_random_uuid(), '{ENDED}', 'fixture-release', '{{}}'::jsonb);
         UPDATE agent_runs SET status = 'running', child_session_id = NULL, clone_id = '{CLONE}',
             resume_metadata_json = jsonb_build_object('spawn_lease_run_id', '{ADMITTED}')
         WHERE id = '{ADMITTED}';"
    ))?;
    Ok(())
}

#[test]
fn dormant_session_end_status_preserves_the_scoped_owner_outcome() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    seed_runs(database.url())?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    let scope = SessionEndScope {
        machine_id: Uuid::parse_str(MACHINE)?,
        project_id: admin
            .query_one(
                "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = $1 RETURNING project_id",
                &[&ENDED],
            )?
            .try_get(0)?,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-end-status-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let effects = Arc::new(Mutex::new(Vec::<StatusEffects>::new()));
    let observed = Arc::clone(&effects);
    let writer = OwnerScopedSessionEndStatus::new(
        &pool,
        Arc::new(move |effect| observed.lock().unwrap().push(effect)),
    );
    let end = |scope, disposition| runtime.block_on(writer.write(scope, ENDED, disposition));
    let foreign = SessionEndScope {
        project_id: Uuid::new_v4(),
        ..scope
    };
    assert!(matches!(
        end(foreign, EndDisposition::SpawnedClear)?,
        EndStatusOutcome::NotFoundInScope
    ));
    assert!(effects.lock().unwrap().is_empty());
    assert!(
        matches!(
            end(scope, EndDisposition::Ordinary)?,
            EndStatusOutcome::AwaitingHandoff
        ),
        "an admitted ordinary end must report the owner's handoff hold"
    );
    assert!(effects.lock().unwrap().is_empty());

    let EndStatusOutcome::Applied(row) = end(scope, EndDisposition::SpawnedClear)? else {
        anyhow::bail!("an admitted spawned clear must expire the awaiting session");
    };
    assert_eq!(row.status.as_deref(), Some("expired"));
    assert!(matches!(
        end(scope, EndDisposition::SpawnedClear)?,
        EndStatusOutcome::AlreadyTerminal
    ));
    let status: String = admin
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&ENDED])?
        .try_get(0)?;
    assert_eq!(status, "expired");
    let effects = effects.lock().unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].event, "session_expired");
    assert_eq!(effects[0].session_id, ENDED);
    assert_eq!(effects[0].project_id, scope.project_id);
    drop(admin);
    database.teardown()?;
    Ok(())
}

#[test]
fn dormant_admitted_session_end_commits_the_bound_status() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    seed_runs(database.url())?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    let scope = SessionEndScope {
        machine_id: Uuid::parse_str(MACHINE)?,
        project_id: admin
            .query_one("SELECT project_id FROM sessions WHERE id = $1", &[&ENDED])?
            .try_get(0)?,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-admitted-end-status-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let effects = Arc::new(Mutex::new(Vec::<StatusEffects>::new()));
    let observed = Arc::clone(&effects);
    let sink: StatusSink = Arc::new(move |effect| observed.lock().unwrap().push(effect));
    let (_, bound) = bind_session_end(None)?;
    let end = |scope| {
        runtime.block_on(write_admitted_session_end_status(
            &pool,
            Arc::clone(&sink),
            &bound,
            scope,
            EndDisposition::Ordinary,
        ))
    };
    let mut status = |id: Uuid| -> anyhow::Result<String> {
        Ok(admin
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&id])?
            .try_get(0)?)
    };
    for foreign in [
        SessionEndScope {
            machine_id: Uuid::new_v4(),
            ..scope
        },
        SessionEndScope {
            project_id: Uuid::new_v4(),
            ..scope
        },
    ] {
        assert!(matches!(end(foreign)?, EndStatusOutcome::NotFoundInScope));
    }
    assert_eq!(status(ENDED)?, "active");
    assert_eq!(status(PARENT)?, "active");
    assert!(effects.lock().unwrap().is_empty());

    let EndStatusOutcome::Applied(row) = end(scope)? else {
        anyhow::bail!("an admitted ordinary SessionEnd must expire its bound active session");
    };
    assert_eq!(row.status.as_deref(), Some("expired"));
    assert_eq!(status(ENDED)?, "expired");
    assert_eq!(status(PARENT)?, "active");
    assert!(matches!(end(scope)?, EndStatusOutcome::AlreadyTerminal));
    let effects = effects.lock().unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].event, "session_expired");
    assert_eq!(effects[0].session_id, ENDED);
    assert_eq!(effects[0].project_id, scope.project_id);
    drop(admin);
    database.teardown()?;
    Ok(())
}

fn release_snapshot(admin: &mut postgres::Client) -> anyhow::Result<Value> {
    Ok(admin
        .query_one(
            "SELECT jsonb_build_object(
                'worktrees', (SELECT count(*) FROM worktrees WHERE agent_session_id = $2),
                'clones', (SELECT count(*) FROM clones WHERE agent_session_id = $2),
                'dispatch_leases', (SELECT count(*) FROM task_dispatch_mutex WHERE run_id = $1),
                'steps', (SELECT count(*) FROM agent_step_instances WHERE session_id = $2),
                'metadata', resume_metadata_json)
             FROM agent_runs WHERE id = $1",
            &[&ADMITTED, &ENDED],
        )?
        .try_get(0)?)
}

#[test]
fn dormant_session_end_releases_through_the_landed_owners() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    seed_runs(database.url())?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    let scope = SessionEndScope {
        machine_id: Uuid::parse_str(MACHINE)?,
        project_id: admin
            .query_one("SELECT project_id FROM sessions WHERE id = $1", &[&ENDED])?
            .try_get(0)?,
    };
    seed_release_owners(&mut admin, scope.project_id)?;
    let seeded = release_snapshot(&mut admin)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-end-release-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let sandbox = SandboxReaping::default();
    let effects = SessionEndEffects::default();
    let end = |admission| {
        let release = OwnerSessionEndReleases::new(&pool, scope, &admission, &sandbox);
        runtime.block_on(terminate_admitted_session_end(
            &pool,
            &effects,
            Arc::new(|_| {}),
            admission,
            SessionEndTermination {
                action: EndedRunAction::Complete,
                result: None,
                tool_calls_count: 0,
                turns_used: 0,
                sandbox_violations: None,
                held_terminals: &[],
            },
            &release,
        ))
    };
    let stale = runtime
        .block_on(admit(ADMITTED))?
        .context("stale admission fixture")?;
    admin.execute(
        "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
        &[&REPLACEMENT, &ENDED],
    )?;
    assert_eq!(end(stale)?, EndedRunOutcome::SessionNotBound);
    assert_eq!(release_snapshot(&mut admin)?, seeded);
    assert!(sandbox.0.lock().unwrap().is_empty());

    admin.execute(
        "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
        &[&ADMITTED, &ENDED],
    )?;
    let admitted = runtime
        .block_on(admit(ADMITTED))?
        .context("exact admission")?;
    let outcome = end(admitted)?;
    let released = release_snapshot(&mut admin)?;
    drop(admin);
    database.teardown()?;

    assert_eq!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    );
    assert_eq!(
        released["worktrees"], 0,
        "admitted SessionEnd must return its worktree"
    );
    assert_eq!(released["clones"], 0);
    assert_eq!(released["dispatch_leases"], 0);
    assert_eq!(released["steps"], 0);
    assert_eq!(released["metadata"]["spawn_lease_run_id"], Value::Null);
    assert_eq!(
        released["metadata"]["sandbox"],
        json!({
            "retained_violation_path": RETAINED_LOG,
            "violation_count": 3,
            "violation_count_truncated": true,
        })
    );
    assert_eq!(
        *sandbox.0.lock().unwrap(),
        [SessionEndSandboxRequest {
            scope,
            session_id: ENDED,
            run_id: ADMITTED,
        }]
    );
    Ok(())
}
