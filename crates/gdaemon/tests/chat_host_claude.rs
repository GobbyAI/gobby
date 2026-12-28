//! The daemon's port of the Claude chat host. Rows with a database run on an isolated hub;
//! the native start witness uses a local fixture CLI.

#[path = "chat_host_claude/endpoint.rs"]
mod endpoint;
#[path = "chat_host_claude/history.rs"]
mod history;
#[path = "chat_host_claude/process.rs"]
mod process;
#[path = "chat_host_claude/queue.rs"]
mod queue;
#[path = "chat_host_claude/transcript.rs"]
mod transcript;
#[path = "chat_host_claude/windows.rs"]
mod windows;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::chat_hosts::claude::ClaudeChatPort;
use gobby_daemon::nodes::agents::sandbox::chat::ChatSandbox;
use gobby_daemon::sessions_ports::PoolContextOverridesRead;
use gobby_daemon::sessions_windows::AiModelWindows;
use gobby_test_support::database::RunDatabase;
use serde_json::Value;
use tempfile::TempDir;
use uuid::Uuid;

const DEPLOYMENT: &str = "claude-chat-port-fixture";
/// The queue of context that waits for a session's next answer.
const QUEUE: &str = "_carried_context";

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-claude-chat-port-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

/// A pool that never connects.
fn no_database() -> Result<Arc<Pool>> {
    pool("postgresql://fixture@127.0.0.1:1/fixture")
}

fn program(path: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().context("a folder")?)?;
    fs::write(path, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn port(root: &Path, pool: Arc<Pool>, machine_id: Uuid) -> ClaudeChatPort {
    let path = root.join("bin").display().to_string();
    let home = root.join("home").display().to_string();
    ClaudeChatPort {
        pool: pool.clone(),
        status: Arc::new(|_| {}),
        machine_id,
        gobby_home: root.join("other-gobby-home"),
        sandbox: Arc::new(ChatSandbox {
            home: root.join("home"),
            gobby_home: root.join("other-gobby-home"),
            build_root: root.canonicalize().expect("fixture root exists"),
            credential_authority_roots: Vec::new(),
        }),
        ambient: BTreeMap::from([("PATH".into(), path), ("HOME".into(), home)]),
        windows: Arc::new(AiModelWindows::new(pool.clone(), None)),
        overrides: Arc::new(PoolContextOverridesRead::new(pool)),
        ai: endpoint::Endpoints::new(None, None).1,
    }
}

/// One daemon with its lease, and two chat sessions in two projects.
struct Hub {
    port: ClaudeChatPort,
    target: TurnIdentity,
    other: TurnIdentity,
    root: TempDir,
    _database: RunDatabase,
}

impl Hub {
    async fn open() -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated test hub")?;
        let pool = pool(database.url())?;
        let [owner, machine] = std::array::from_fn(|_| Uuid::new_v4());
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{owner}', '{owner}@fixture.test', 'Fixture', 'x'); \
                 INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{machine}', '{machine}', '{owner}');"
            ))
            .await?;
        let target = chat(&pool, machine).await?;
        let other = chat(&pool, machine).await?;
        let root = tempfile::tempdir()?;
        let hub = Self {
            port: port(root.path(), pool, machine),
            target,
            other,
            root,
            _database: database,
        };
        hub.take_lease(1).await?;
        Ok(hub)
    }

    fn pool(&self) -> &Pool {
        &self.port.pool
    }

    /// Another daemon stores its lease. This one has not noticed.
    async fn lose_lease(&self, epoch: i64) -> Result<()> {
        self.pool()
            .get()
            .await?
            .execute(
                "INSERT INTO deployment_runtime \
                 (deployment_token, fencing_epoch, grant_signing_secret) \
                 VALUES ($1, $2, 'synthetic') \
                 ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = $2",
                &[&DEPLOYMENT, &epoch],
            )
            .await?;
        Ok(())
    }

    async fn take_lease(&self, epoch: i64) -> Result<()> {
        self.lose_lease(epoch).await?;
        self.pool().rebind_fence(WriteFence::new(DEPLOYMENT, epoch));
        Ok(())
    }

    async fn store(&self, target: &TurnIdentity, variables: Value) -> Result<()> {
        let session: Uuid = target.session_id.parse()?;
        self.pool()
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) \
                 VALUES ($1, $2::text::jsonb) \
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&session, &variables.to_string()],
            )
            .await?;
        Ok(())
    }

    /// The stored variables with their time of change, or nothing without a row.
    async fn stored(&self, target: &TurnIdentity) -> Result<Option<(Value, String)>> {
        let session: Uuid = target.session_id.parse()?;
        let row = self
            .pool()
            .get()
            .await?
            .query_opt(
                "SELECT variables::text, updated_at::text FROM session_variables \
                 WHERE session_id = $1",
                &[&session],
            )
            .await?;
        row.map(|row| {
            let variables: String = row.get(0);
            Ok((serde_json::from_str(&variables)?, row.get(1)))
        })
        .transpose()
    }

    async fn queue(&self, target: &TurnIdentity) -> Result<Value> {
        let stored = self.stored(target).await?;
        Ok(stored.map_or(Value::Null, |(variables, _)| variables[QUEUE].clone()))
    }

    fn folder(&self) -> PathBuf {
        self.root.path().to_owned()
    }
}

async fn chat(pool: &Pool, machine: Uuid) -> Result<TurnIdentity> {
    let [project, session, conversation] = std::array::from_fn(|_| Uuid::new_v4());
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{project}', 'chat-{project}'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
             VALUES ('{session}', '{session}', '{machine}', 'claude', '{project}', 'active');"
        ))
        .await?;
    Ok(TurnIdentity {
        conversation_id: conversation.to_string(),
        project_id: project.to_string(),
        session_id: session.to_string(),
    })
}
