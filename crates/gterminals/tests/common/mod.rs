#![allow(dead_code)] // Each test binary uses a different subset.

//! Isolated test-hub schema and terminal row fixture shared by DB-backed tests.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_terminals::host::PostgresEpochAuthority;
use gobby_terminals::repository::{self, Backend, Ownership, State, Terminal};
use serde_json::json;
use uuid::Uuid;

/// The one environment read of the terminal tests: `DATABASE_URL` through the shared guard entry.
pub fn database_url_from(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, gobby_test_support::hub_guard::DbUrlError> {
    gobby_test_support::hub_guard::database_url_with_env(env)
}

/// The isolated test hub from the process environment, or an error when it is unset or refused.
pub fn test_database_url() -> anyhow::Result<String> {
    Ok(database_url_from(&|name| std::env::var(name).ok())?)
}

#[test]
fn database_url_comes_from_the_shared_entry() {
    use gobby_test_support::hub_guard::DbUrlError;
    const TEST_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test";
    const LIVE_HUB: &str = "postgresql://gobby:gobby@localhost:60891/gobby";
    let only_database_url = |name: &str| (name == "DATABASE_URL").then(|| TEST_HUB.to_string());
    assert_eq!(
        database_url_from(&only_database_url),
        Ok(TEST_HUB.to_string())
    );
    let live_hub = |name: &str| (name == "DATABASE_URL").then(|| LIVE_HUB.to_string());
    assert!(matches!(
        database_url_from(&live_hub),
        Err(DbUrlError::Refused(_))
    ));
}

pub struct Hub {
    url: String,
    schema: String,
    pub pool: Pool,
}

impl Hub {
    pub async fn recovery_pool(&self, epoch: i64) -> anyhow::Result<(&Pool, WriteFence)> {
        let token = Uuid::new_v4().simple().to_string();
        let fence = WriteFence::new(&token, epoch);
        let url = self.url.clone();
        let schema = self.schema.clone();
        tokio::task::spawn_blocking(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            admin.batch_execute(&format!(
                "CREATE TABLE {schema}.deployment_runtime (
                    deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL);
                 GRANT SELECT ON {schema}.deployment_runtime TO gobby_daemon_runtime;"
            ))?;
            admin.execute(
                &format!("INSERT INTO {schema}.deployment_runtime VALUES ($1, $2)"),
                &[&token, &epoch],
            )?;
            anyhow::Ok(())
        })
        .await??;
        self.pool.rebind_fence(fence.clone());
        Ok((&self.pool, fence))
    }

    pub async fn new() -> anyhow::Result<Self> {
        let url = test_database_url()?;
        let schema = format!("gobby_terminal_reconcile_{}", Uuid::new_v4().simple());
        let admin_url = url.clone();
        let owned_schema = schema.clone();
        tokio::task::spawn_blocking(move || {
            let baseline = include_str!("../../../gcore/assets/schema/baseline.sql");
            let terminal_ddl = baseline
                .split_once("CREATE TABLE terminals (")
                .expect("canonical terminal table")
                .1
                .split_once("\n);")
                .expect("terminal table end")
                .0;
            let mut admin = gobby_core::postgres::connect_readwrite(&admin_url)?;
            admin.batch_execute(&format!(
                "SET statement_timeout = 5000;
                 CREATE SCHEMA {owned_schema};
                 CREATE TABLE {owned_schema}.terminals ({terminal_ddl}\n);
                 ALTER TABLE {owned_schema}.terminals ADD PRIMARY KEY (id);
                 CREATE UNIQUE INDEX ON {owned_schema}.terminals (spawn_key);
                 CREATE UNIQUE INDEX ON {owned_schema}.terminals (locator_key)
                    WHERE locator_key IS NOT NULL AND state IN ('pending','live');
                 CREATE TABLE {owned_schema}.reconcile_faults(stage text PRIMARY KEY);
                 CREATE FUNCTION {owned_schema}.inject_terminal_fault() RETURNS trigger
                    LANGUAGE plpgsql AS $fault$
                    BEGIN
                      IF EXISTS(SELECT 1 FROM {owned_schema}.reconcile_faults
                                WHERE stage=TG_ARGV[0]) THEN
                        RAISE EXCEPTION 'injected % failure', TG_ARGV[0];
                      END IF;
                      RETURN NEW;
                    END; $fault$;
                 CREATE TRIGGER fail_terminal_write BEFORE UPDATE ON {owned_schema}.terminals
                    FOR EACH ROW EXECUTE FUNCTION {owned_schema}.inject_terminal_fault('terminal_write');
                 CREATE CONSTRAINT TRIGGER fail_terminal_commit
                    AFTER UPDATE ON {owned_schema}.terminals DEFERRABLE INITIALLY DEFERRED
                    FOR EACH ROW EXECUTE FUNCTION {owned_schema}.inject_terminal_fault('commit');
                 CREATE TABLE {owned_schema}.agent_runs (
                    id uuid PRIMARY KEY, terminal_id uuid, machine_id uuid NOT NULL,
                    status text NOT NULL, pid integer, terminal_reason text,
                    completed_at timestamptz, updated_at timestamptz DEFAULT now(),
                    pending_terminal_action text, pending_terminal_reason text,
                    termination_requested_at timestamptz);
                 GRANT USAGE ON SCHEMA {owned_schema} TO gobby_daemon_runtime;
                 GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {owned_schema}
                    TO gobby_daemon_runtime;"
            ))?;
            let epochs = include_str!("../../../gcore/assets/schema/migrations/468_terminal_host_epochs.sql");
            admin.batch_execute(&epochs.replace("public.", &format!("{owned_schema}.")))?;
            let pane_binding = include_str!(
                "../../../gcore/assets/schema/migrations/504_terminal_last_bound_session.sql"
            );
            admin.batch_execute(&format!("SET search_path TO {owned_schema};\n{pane_binding}"))?;
            anyhow::Ok(())
        })
        .await??;
        let pool = Pool::build(
            &format!("{url}?options=-c%20search_path%3D{schema}"),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-terminal-reconcile-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Self { url, schema, pool })
    }

    pub fn epoch_authority(&self) -> anyhow::Result<PostgresEpochAuthority> {
        let pool = Pool::build(
            &format!("{}?options=-c%20search_path%3D{}", self.url, self.schema),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-terminal-epoch-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(PostgresEpochAuthority::new(pool))
    }

    /// A second pool over the same isolated schema, shared with the coordinator.
    pub fn coordinator_pool(&self) -> anyhow::Result<Arc<Pool>> {
        let pool = Pool::build(
            &format!("{}?options=-c%20search_path%3D{}", self.url, self.schema),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-terminal-write-route-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Arc::new(pool))
    }

    pub async fn insert(&self, terminal: &Terminal) -> anyhow::Result<()> {
        self.pool
            .transaction(None, async |tx| {
                repository::insert(tx, terminal).await?;
                anyhow::Ok(())
            })
            .await
    }

    pub async fn get(&self, id: Uuid) -> anyhow::Result<Terminal> {
        self.pool
            .transaction(None, async |tx| {
                Ok(repository::get(tx, id).await?.expect("stored terminal"))
            })
            .await
    }

    pub async fn fault(&self, stage: Option<&str>) -> anyhow::Result<()> {
        self.pool
            .transaction(None, async |tx| {
                tx.execute("DELETE FROM reconcile_faults", &[]).await?;
                if let Some(stage) = stage {
                    tx.execute("INSERT INTO reconcile_faults(stage) VALUES($1)", &[&stage])
                        .await?;
                }
                anyhow::Ok(())
            })
            .await
    }

    /// Rotates the deployment's epoch, as a successor does when it takes the lease. This hub's
    /// own pool follows it, so a test can still read the rows.
    pub async fn supersede(&self, fence: &WriteFence) -> anyhow::Result<()> {
        let (url, schema) = (self.url.clone(), self.schema.clone());
        let next = WriteFence::new(fence.token(), fence.epoch() + 1);
        let (token, epoch) = (next.token().to_owned(), next.epoch());
        tokio::task::spawn_blocking(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            let changed = admin.execute(
                &format!(
                    "UPDATE {schema}.deployment_runtime SET fencing_epoch=$2
                     WHERE deployment_token=$1"
                ),
                &[&token, &epoch],
            )?;
            anyhow::ensure!(changed == 1, "the deployment has no epoch to rotate");
            anyhow::Ok(())
        })
        .await??;
        self.pool.rebind_fence(next);
        Ok(())
    }

    /// Whether a successor's startup gate would pass now: nobody holds the write fence.
    pub async fn successor_may_start(&self, fence: &WriteFence) -> anyhow::Result<bool> {
        let (url, key) = (self.url.clone(), fence.key());
        tokio::task::spawn_blocking(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            // Its own statement is the transaction, so a granted lock is released at once.
            let row = admin.query_one("SELECT pg_try_advisory_xact_lock($1)", &[&key])?;
            anyhow::Ok(row.try_get(0)?)
        })
        .await?
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let url = self.url.clone();
        let schema = self.schema.clone();
        let cleanup = std::thread::spawn(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            admin.batch_execute(&format!(
                "SET statement_timeout = 5000; DROP SCHEMA IF EXISTS {schema} CASCADE"
            ))?;
            anyhow::Ok(())
        })
        .join();
        if !std::thread::panicking() {
            cleanup
                .expect("schema cleanup thread")
                .expect("schema cleanup");
        }
    }
}

pub fn terminal() -> Terminal {
    let now: DateTime<Utc> = "2026-10-01T12:00:00Z".parse().expect("fixture timestamp");
    Terminal {
        id: Uuid::new_v4(),
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Pending,
        spawn_key: Some(Uuid::new_v4().to_string()),
        machine_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
        session_id: Some(Uuid::new_v4()),
        agent_run_id: Some(Uuid::new_v4()),
        locator: None,
        locator_key: None,
        title: Some("Repository reconciliation".into()),
        host_epoch: None,
        rows: Some(40),
        cols: Some(120),
        attempt_generation: 3,
        attempt_started_at: now,
        process: Some(json!({"pgid": 1234, "start_time": 123.25, "attempt_owner": "retained"})),
        unresolved_writes: json!({"action-1": {"epoch": "E", "seq": 7}}),
        automatic_write_quarantined_at: Some(now),
        automatic_write_quarantine_action_key: Some("action-1".into()),
        created_at: now,
        updated_at: now,
        liveness_at: Some(now),
    }
}

impl Hub {
    /// Moves the terminal's attempt generation, the row identity a held action binds to.
    pub async fn bump_attempt_generation(&self, terminal: Uuid) -> anyhow::Result<()> {
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = $1",
                    &[&terminal],
                )
                .await?;
                anyhow::Ok(())
            })
            .await
    }
}
