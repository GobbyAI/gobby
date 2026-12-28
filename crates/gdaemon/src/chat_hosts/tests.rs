use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use uuid::Uuid;

use crate::hook_handlers::test_support::with_hook_database_on_prepared;

mod config;
mod lifecycle;
mod stored;

const OWNER: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const OTHER_MACHINE: Uuid = Uuid::from_u128(3);
const PROJECT: Uuid = Uuid::from_u128(4);
const OTHER_PROJECT: Uuid = Uuid::from_u128(5);
const CHAT: Uuid = Uuid::from_u128(6);
const TERMINAL: Uuid = Uuid::from_u128(7);
const REMOTE_CHAT: Uuid = Uuid::from_u128(8);
const OTHER_CHAT: Uuid = Uuid::from_u128(9);
const DEPLOYMENT: &str = "chat-host-test-fixture";

fn target(session: Uuid) -> TurnIdentity {
    TurnIdentity {
        conversation_id: session.to_string(),
        session_id: session.to_string(),
        project_id: PROJECT.to_string(),
    }
}

fn database<T>(test: impl AsyncFnOnce(Arc<Pool>) -> Result<T>) -> Result<T> {
    database_with_owner(async |pool, _| test(pool).await)
}

fn database_with_owner<T>(test: impl AsyncFnOnce(Arc<Pool>, String) -> Result<T>) -> Result<T> {
    let owner_url = OnceLock::new();
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| {
            seed(url)?;
            owner_url
                .set(url.to_owned())
                .map_err(|_| anyhow::anyhow!("fixture database already prepared"))
        },
        async |pool| {
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            let url = owner_url.get().context("fixture database owner")?;
            test(pool, url.clone()).await
        },
    )
}

fn seed(url: &str) -> Result<()> {
    let mut db = connect_readwrite_without_grant(url)?;
    db.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'chat-host@example.test', 'Fixture', 'fixture')",
        &[&OWNER],
    )?;
    db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ($1, 'chat-host', $3), ($2, 'other-chat-host', $3)",
        &[&MACHINE, &OTHER_MACHINE, &OWNER],
    )?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'chat'), ($2, 'other-chat')",
        &[&PROJECT, &OTHER_PROJECT],
    )?;
    db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&DEPLOYMENT],
    )?;
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type, model, chat_mode, approved_tools_json)
         VALUES ($1, 'first-provider-id', $5, 'claude', $7, 1,
                 'active', 'web_chat', 'fixture-model', 'bypass', '[\"Read\"]'),
                ($2, 'terminal-provider-id', $5, 'claude', $7, 2,
                 'active', 'terminal', NULL, 'bypass', NULL),
                ($3, 'remote-provider-id', $6, 'claude', $7, 3,
                 'active', 'web_chat', NULL, 'bypass', NULL),
                ($4, 'other-provider-id', $5, 'codex', $8, 1,
                 'active', 'web_chat', NULL, 'bypass', NULL)",
        &[
            &CHAT,
            &TERMINAL,
            &REMOTE_CHAT,
            &OTHER_CHAT,
            &MACHINE,
            &OTHER_MACHINE,
            &PROJECT,
            &OTHER_PROJECT,
        ],
    )?;
    Ok(())
}

async fn session_row(pool: &Pool, session: Uuid) -> Result<tokio_postgres::Row> {
    pool
        .get()
        .await?
        .query_opt(
            "SELECT s.status, s.external_id, s.approved_tools_json, s.chat_mode, s.project_id, s.seq_num,
                    s.source, s.workspace_path, s.workspace_generation,
                    COALESCE(v.variables, '{}'::jsonb) AS variables
             FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
             WHERE s.id = $1",
            &[&session],
        )
        .await?
        .context("fixture session row")
}
