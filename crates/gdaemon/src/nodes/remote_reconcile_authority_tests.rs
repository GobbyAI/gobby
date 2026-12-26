use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::{Uuid, uuid};

use super::{
    AbsentTerminal, DeadReasonInputs, WorkspaceAuthority, apply_absent_started, fence_stop_epoch,
    settle_exact_stop,
};
use crate::node_commands::{ReplyResult, StopExactResult, StopExactStatus};

const DEPLOYMENT: &str = "reconcile-confirmed-authority-test";
const HOST_EPOCH: &str = "authority-fixture-host";
const HUB: Uuid = uuid!("26033000-0000-4000-8000-000000000001");
const NODE: Uuid = uuid!("26033000-0000-4000-8000-000000000002");
const OWNER: Uuid = uuid!("26033000-0000-4000-8000-000000000003");
const PROJECT: Uuid = uuid!("26033000-0000-4000-8000-000000000004");
const SESSION: Uuid = uuid!("26033000-0000-4000-8000-000000000005");
const WORKTREE: Uuid = uuid!("26033000-0000-4000-8000-000000000006");
const RUN: Uuid = uuid!("26033000-0000-4000-8000-000000000007");
const TERM: Uuid = uuid!("26033000-0000-4000-8000-000000000008");

async fn authority_fixture() -> Result<(RunDatabase, Pool)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-reconcile-authority-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                VALUES ('{DEPLOYMENT}', 1, 'fixture');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{OWNER}', 'reconcile-authority@example.test', 'fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{HUB}', 'fixture-hub', '{OWNER}'), ('{NODE}', 'fixture-node', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'authority-fixture-project');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                VALUES ('{SESSION}', '{SESSION}', '{NODE}', 'codex', '{PROJECT}', 1, 'active');
             INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
                VALUES ('{WORKTREE}', '{PROJECT}', '{NODE}', '/fixture/held-worktree');
             INSERT INTO agent_runs (
                 id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
                 worktree_id, resume_metadata_json
             ) VALUES (
                 '{RUN}', '{NODE}', '{SESSION}', '{SESSION}', 'codex', 'fixture', 'running',
                 '{WORKTREE}', '{{\"unrelated\": true}}'::jsonb
             );
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{TERM}', 'native', 'gobby', 'live', '{RUN}', '{NODE}', '{PROJECT}',
                 '{SESSION}', '{RUN}', '{{\"host_terminal_id\":\"fixture-slot\"}}'::jsonb,
                 'native:{HOST_EPOCH}:fixture-slot', '{HOST_EPOCH}');
             UPDATE agent_runs SET terminal_id = '{TERM}' WHERE id = '{RUN}';"
        ))
        .await?;
    Ok((database, pool))
}

#[tokio::test]
async fn matching_stop_with_confirmed_authority_releases_the_hold() -> Result<()> {
    let (_database, pool) = authority_fixture().await?;
    let row = AbsentTerminal {
        machine_id: NODE,
        run_id: RUN,
        terminal_id: TERM,
    };
    let inputs = DeadReasonInputs {
        hub_machine_id: HUB,
        completion_unsettled: false,
        exits_without_session_end: |_| false,
    };
    assert_eq!(
        apply_absent_started(&pool, Arc::new(|_| {}), row, 1, inputs).await?,
        None
    );
    let client = pool.get().await?;
    let sql = "SELECT status, (resume_metadata_json -> 'remote_stop')::text,
                      resume_metadata_json -> 'unrelated' = 'true'::jsonb, worktree_id
               FROM agent_runs WHERE id = $1";
    let before = client.query_one(sql, &[&RUN]).await?;
    assert_eq!(before.get::<_, String>(0), "running");
    assert!(before.get::<_, Option<String>>(1).is_some());

    let reply = ReplyResult::StopExact(StopExactResult {
        status: StopExactStatus::Stopped,
        observed_host_epoch: Some(HOST_EPOCH.to_owned()),
    });
    let epoch = fence_stop_epoch(Ok(&reply)).context("matching test proof")?;
    let settled = settle_exact_stop(
        &pool,
        Arc::new(|_| {}),
        row,
        1,
        inputs,
        epoch,
        WorkspaceAuthority::Confirmed,
    )
    .await?
    .context("the matching proof settled the run with confirmed authority")?;
    assert!(settled.run_failed);
    let after = client.query_one(sql, &[&RUN]).await?;
    assert_eq!(after.get::<_, String>(0), "error");
    assert!(after.get::<_, Option<String>>(1).is_none());
    assert!(after.get::<_, bool>(2));
    assert_eq!(after.get::<_, Option<Uuid>>(3), Some(WORKTREE));
    Ok(())
}
