use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use uuid::Uuid;

pub const SESSION: Uuid = Uuid::from_u128(0x33000000000040008000000000000001);
pub const OTHER: Uuid = Uuid::from_u128(0x33000000000040008000000000000002);
pub const PROJECT: Uuid = Uuid::from_u128(0x33000000000040008000000000000003);
const USER: Uuid = Uuid::from_u128(0x33000000000040008000000000000004);
pub const MACHINE: Uuid = Uuid::from_u128(0x33000000000040008000000000000005);

pub const LIVE_PANE: Uuid = Uuid::from_u128(0x33000000000040008000000000000022);
pub const PENDING_PANE: Uuid = Uuid::from_u128(0x33000000000040008000000000000021);

pub fn with_db(test: impl AsyncFnOnce(Arc<Pool>) -> Result<()>) -> Result<()> {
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
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-test-activation".into(),
                    acquire_timeout: Duration::from_secs(10),
                },
            )?;
            batch(
                &pool,
                &format!(
                    "INSERT INTO users (id, email, name, password_hash)
                        VALUES ('{USER}', 'activation@example.test', 'Synthetic', 'synthetic');
                     INSERT INTO machines (id, hostname, owner_user_id, ref)
                        VALUES ('{MACHINE}', 'activation', '{USER}', 1);
                     INSERT INTO projects (id, name)
                        VALUES ('{PROJECT}', 'fixture-project');
                     INSERT INTO sessions
                        (id, external_id, machine_id, source, project_id, seq_num)
                        VALUES ('{SESSION}', 'activation', '{MACHINE}', 'codex', '{PROJECT}', 9),
                               ('{OTHER}', 'other', '{MACHINE}', 'codex', '{PROJECT}', 10);"
                ),
            )
            .await?;
            test(Arc::new(pool)).await
        });
    database.teardown()?;
    result
}

pub async fn batch(pool: &Pool, sql: &str) -> Result<()> {
    pool.get().await?.batch_execute(sql).await?;
    Ok(())
}

pub async fn owner_ddl(pool: &Pool, sql: &str) -> Result<()> {
    // Run the role changes and DDL in one implicit transaction.
    batch(
        pool,
        &format!("RESET ROLE; {sql} SET ROLE gobby_daemon_runtime;"),
    )
    .await
}

pub async fn put_variables(pool: &Pool, variables: &Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1, $2::text::jsonb)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&SESSION, &variables.to_string()],
        )
        .await?;
    Ok(())
}

pub async fn stored_variables(pool: &Pool) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(serde_json::from_str(row.get::<_, &str>(0))?)
}

pub async fn seed_steps(pool: &Pool) -> Result<()> {
    batch(
        pool,
        &format!(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES ('{SESSION}', '{SESSION}', 'synthetic-previous', '{{}}'),
                    ('{OTHER}', '{OTHER}', 'synthetic-unrelated', '{{}}')
             ON CONFLICT (session_id) DO NOTHING;"
        ),
    )
    .await
}

pub async fn step_sessions(pool: &Pool) -> Result<Vec<Uuid>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT session_id FROM agent_step_instances ORDER BY session_id",
            &[],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

pub async fn seed_panes(pool: &Pool) -> Result<()> {
    let workspace = Uuid::from_u128(0x33000000000040008000000000000010);
    let tab = Uuid::from_u128(0x33000000000040008000000000000011);
    batch(
        pool,
        &format!(
            r#"INSERT INTO workspaces (id, machine_id, ref, name)
                  VALUES ('{workspace}', '{MACHINE}', 1, 'fixture');
               INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                  VALUES ('{tab}', '{workspace}', 1, '{PROJECT}', 0,
                          '{{"kind":"pane","pane_id":"{LIVE_PANE}"}}');"#
        ),
    )
    .await?;
    let client = pool.get().await?;
    for (index, session, state, pane, label) in [
        (1_i32, SESSION, "live", LIVE_PANE, Some("live")),
        (2, SESSION, "pending", PENDING_PANE, Some("pending")),
        (
            3,
            SESSION,
            "exited",
            Uuid::from_u128(LIVE_PANE.as_u128() + 1),
            Some("exited"),
        ),
        (
            4,
            SESSION,
            "pending",
            Uuid::from_u128(LIVE_PANE.as_u128() + 2),
            None,
        ),
        (
            5,
            OTHER,
            "pending",
            Uuid::from_u128(LIVE_PANE.as_u128() + 3),
            Some("other"),
        ),
    ] {
        let terminal = Uuid::from_u128(workspace.as_u128() + 5 + index as u128);
        let key = format!("activation-{index}");
        let locator = (state == "live").then_some("{}");
        let locator_key = locator.map(|_| key.as_str());
        client
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                        project_id, session_id, locator, locator_key, host_epoch)
                 VALUES ($1, 'native', 'gobby', $2, $3, $4, $5, $6, $7::text::jsonb, $8, $8)",
                &[
                    &terminal,
                    &state,
                    &key,
                    &MACHINE,
                    &PROJECT,
                    &session,
                    &locator,
                    &locator_key,
                ],
            )
            .await?;
        client
            .execute(
                "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label)
                 VALUES ($1, $2, $3, $4, TRUE, $5)",
                &[&pane, &tab, &index, &terminal, &label],
            )
            .await?;
    }
    Ok(())
}

pub async fn rows_snapshot(pool: &Pool) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT jsonb_build_array(
                 (SELECT jsonb_agg(to_jsonb(v) ORDER BY v.session_id) FROM session_variables v),
                 (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.session_id) FROM agent_step_instances s),
                 (SELECT jsonb_agg(to_jsonb(p) ORDER BY p.id) FROM workspace_panes p)
             )::text",
            &[],
        )
        .await?;
    Ok(serde_json::from_str(row.get::<_, &str>(0))?)
}

pub async fn labels(pool: &Pool) -> Result<Vec<Option<String>>> {
    let rows = pool
        .get()
        .await?
        .query("SELECT label FROM workspace_panes ORDER BY ref", &[])
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}
