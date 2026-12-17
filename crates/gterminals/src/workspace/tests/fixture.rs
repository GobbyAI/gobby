use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use serde_json::Value;
use uuid::Uuid;

const BASELINE: &str = include_str!("../../../../gcore/assets/schema/baseline.sql");
const WORKSPACES: &str =
    include_str!("../../../../gcore/assets/schema/migrations/440_add_workspaces.sql");
const DEFAULT_PROJECT: &str =
    include_str!("../../../../gcore/assets/schema/migrations/449_workspace_default_project.sql");
const PANE_ROLE: &str =
    include_str!("../../../../gcore/assets/schema/migrations/457_workspace_pane_role.sql");
const SEED_WORKSPACE: &str =
    include_str!("../../../../../tests/contracts/v3/seeds/cli_v3_workspace.sql");
const SEED_LAYOUT: &str =
    include_str!("../../../../../tests/contracts/v3/seeds/cli_v3_workspace_layout.sql");

pub(super) struct Fixture {
    schema: Schema,
    pub pool: Arc<Pool>,
}

struct Schema {
    url: String,
    name: String,
}

/// A transaction that another session keeps open until it is released or dropped.
pub(super) struct Held {
    release: std::sync::mpsc::Sender<()>,
    session: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Held {
    pub(super) async fn release(self) -> anyhow::Result<()> {
        drop(self.release);
        self.session.await?
    }
}

impl Fixture {
    /// Runs `sql` as the schema owner in a transaction that stays open, keeping its locks.
    pub(super) async fn hold(&self, sql: &str) -> anyhow::Result<Held> {
        let (url, name, sql) = (
            self.schema.url.clone(),
            self.schema.name.clone(),
            sql.to_owned(),
        );
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (locked, ready) = tokio::sync::oneshot::channel();
        let session = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut connection = gobby_core::postgres::connect_readwrite(&url)?;
            connection.batch_execute(&format!(
                "SET statement_timeout = 5000; SET search_path TO {name}; BEGIN; {sql}"
            ))?;
            let _ = locked.send(());
            let _ = released.recv();
            connection.batch_execute("ROLLBACK")?;
            Ok(())
        });
        if ready.await.is_err() {
            session.await??;
            anyhow::bail!("the lock session ended early");
        }
        Ok(Held { release, session })
    }

    pub(super) async fn new() -> anyhow::Result<Self> {
        let url =
            gobby_test_support::hub_guard::database_url_with_env(&|name| std::env::var(name).ok())?;
        let schema = Schema {
            url,
            name: format!("gobby_workspace_test_{}", Uuid::new_v4().simple()),
        };
        tokio::task::spawn_blocking(move || {
            let separator = if schema.url.contains('?') { '&' } else { '?' };
            let pool = Pool::build(
                &format!(
                    "{}{separator}options=-c%20search_path%3D{}",
                    schema.url, schema.name
                ),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-workspace-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let mut connection = gobby_core::postgres::connect_readwrite(&schema.url)?;
            let mut setup = connection.transaction()?;
            setup.batch_execute(&format!(
                "SET LOCAL statement_timeout = 5000;
                 CREATE SCHEMA {name};
                 SET LOCAL search_path TO {name};",
                name = schema.name,
            ))?;
            for table in ["machines", "projects", "worktrees", "terminals"] {
                let prefix = format!("CREATE TABLE {table} (");
                let (_, rest) = BASELINE.split_once(&prefix).context("baseline table")?;
                let (body, _) = rest.split_once("\n);").context("baseline table end")?;
                setup.batch_execute(&format!(
                    "{prefix}{body}\n); ALTER TABLE {table} ADD PRIMARY KEY (id);"
                ))?;
            }
            setup.batch_execute(WORKSPACES)?;
            setup.batch_execute(DEFAULT_PROJECT)?;
            setup.batch_execute(PANE_ROLE)?;
            setup.batch_execute(
                "INSERT INTO machines (id, ref, hostname, owner_user_id) VALUES
                    ('21000000-0000-4000-8000-000000000002', 2, 'local-node',
                     '21000000-0000-4000-8000-000000000001'),
                    ('21000000-0000-4000-8000-000000000003', 3, 'other-node',
                     '21000000-0000-4000-8000-000000000001');
                 INSERT INTO projects (id, name) VALUES
                    ('00000000-0000-0000-0000-000000000e2e', 'Synthetic project');
                 INSERT INTO workspaces (id, machine_id, ref, name) VALUES
                    ('a3110000-0000-4000-8000-00000000001a',
                     '21000000-0000-4000-8000-000000000002', 22, 'second-workspace'),
                    ('a3110000-0000-4000-8000-00000000001b',
                     '21000000-0000-4000-8000-000000000003', 0, 'other-workspace');",
            )?;
            setup.batch_execute(SEED_WORKSPACE)?;
            setup.batch_execute(SEED_LAYOUT)?;
            setup.batch_execute(&format!(
                "GRANT USAGE ON SCHEMA {} TO gobby_daemon_runtime;
                 GRANT UPDATE ON machines TO gobby_daemon_runtime;
                 GRANT SELECT ON machines, projects, worktrees, terminals TO gobby_daemon_runtime;
                 GRANT UPDATE (unresolved_writes, updated_at) ON terminals TO gobby_daemon_runtime;",
                schema.name,
            ))?;
            setup.commit()?;
            Ok(Self {
                schema,
                pool: Arc::new(pool),
            })
        })
        .await?
    }

    /// Runs `sql` as the schema owner on its own connection, outside the runtime pool.
    pub(super) async fn seed(&self, sql: &str) -> anyhow::Result<()> {
        let (url, name, sql) = (
            self.schema.url.clone(),
            self.schema.name.clone(),
            sql.to_owned(),
        );
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut connection = gobby_core::postgres::connect_readwrite(&url)?;
            connection.batch_execute(&format!(
                "SET statement_timeout = 5000; SET search_path TO {name}; {sql}"
            ))?;
            Ok(())
        })
        .await?
    }

    pub(super) async fn snapshot(&self) -> anyhow::Result<Value> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT jsonb_build_object(
                'workspaces', (SELECT COALESCE(jsonb_agg(to_jsonb(w) ORDER BY w.id), '[]')
                               FROM workspaces w),
                'tabs', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]')
                         FROM workspace_tabs t),
                'panes', (SELECT COALESCE(jsonb_agg(to_jsonb(p) ORDER BY p.id), '[]')
                          FROM workspace_panes p))::text",
                &[],
            )
            .await?;
        Ok(serde_json::from_str(row.try_get(0)?)?)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let url = self.schema.url.clone();
        let schema = self.schema.name.clone();
        let cleanup = std::thread::spawn(move || -> anyhow::Result<()> {
            let mut connection = gobby_core::postgres::connect_readwrite(&url)?;
            connection.batch_execute(&format!(
                "SET statement_timeout = 5000; DROP SCHEMA {schema} CASCADE"
            ))?;
            Ok(())
        })
        .join();
        if !std::thread::panicking() {
            cleanup
                .expect("schema cleanup thread")
                .expect("schema cleanup");
        }
    }
}
