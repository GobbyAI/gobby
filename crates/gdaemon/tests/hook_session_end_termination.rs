use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::termination::{EndedRunAction, EndedRunOutcome, EndedSessionRun};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::hook_session_end::{
    SessionEndRelease, SessionEndReleases, SessionEndTermination, terminate_admitted_session_end,
    terminate_session_end,
};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        lookup::{BindingOrigin, BindingRow, bind_lookup_row},
        managed::{
            AdmittedSessionEndRun, FinalizationFailure, ManagedIdentity, ManagedRunOwner,
            ManagedRunState, admit_session_end_run,
        },
    },
};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::json;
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

async fn admit(supplied_run_id: Uuid) -> anyhow::Result<Option<AdmittedSessionEndRun>> {
    let mut event = HookEvent {
        event_type: HookEventType::SessionEnd,
        session_id: "ended".into(),
        source: SessionSource::Codex,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: Some(MACHINE.into()),
        data: [(
            "terminal_context".into(),
            json!({"gobby_agent_run_id": supplied_run_id}),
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
    let bound = bind_lookup_row(
        &mut event,
        EpochScope::Local,
        MACHINE,
        Some(BindingRow {
            id: ENDED.to_string(),
            machine_id: Some(MACHINE.into()),
            session_type: "terminal".into(),
            terminal_context: None,
        }),
        BindingOrigin::Ordinary,
    )
    .context("fixture session must bind")?;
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
