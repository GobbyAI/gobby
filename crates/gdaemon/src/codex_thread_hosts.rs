//! Dormant storage seam for the hub's Codex thread owners.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::coordinator::StartupKey;
use gobby_ingress::sessions::shared_host_claim::{ThreadHostRegistry, WorkerHost};
use tokio_postgres::types::ToSql;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThreadHost {
    pub pid: i32,
    pub create_time: f64,
}

pub struct ThreadHosts<'a> {
    pool: &'a Pool,
    hub_machine: &'a str,
}

impl<'a> ThreadHosts<'a> {
    pub fn new(pool: &'a Pool, hub_machine: &'a str) -> Self {
        Self { pool, hub_machine }
    }

    pub async fn thread_host(&self, thread: &str) -> anyhow::Result<Option<ThreadHost>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT host_pid, host_create_time FROM codex_thread_hosts
             WHERE machine_id = $1 AND external_id = $2",
                &[&self.hub_machine, &thread],
            )
            .await?;
        row.map(|row| {
            Ok(ThreadHost {
                pid: row.try_get(0)?,
                create_time: row.try_get(1)?,
            })
        })
        .transpose()
    }

    pub async fn register(
        &self,
        thread: &str,
        host: ThreadHost,
        displaced: Option<ThreadHost>,
    ) -> anyhow::Result<bool> {
        let changed = if let Some(displaced) = displaced {
            self.write(
                "UPDATE codex_thread_hosts
                 SET host_pid = $3, host_create_time = $4, seen_at = clock_timestamp()
                 WHERE machine_id = $1 AND external_id = $2
                   AND ((host_pid = $5 AND host_create_time = $6)
                     OR (host_pid = $3 AND host_create_time = $4))",
                &[
                    &self.hub_machine,
                    &thread,
                    &host.pid,
                    &host.create_time,
                    &displaced.pid,
                    &displaced.create_time,
                ],
            )
            .await?
        } else {
            self.write(
                "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (machine_id, external_id) DO UPDATE
                 SET seen_at = clock_timestamp()
                 WHERE codex_thread_hosts.host_pid = EXCLUDED.host_pid
                   AND codex_thread_hosts.host_create_time = EXCLUDED.host_create_time",
                &[&self.hub_machine, &thread, &host.pid, &host.create_time],
            ).await?
        };
        Ok(changed == 1)
    }

    pub async fn refresh(&self, thread: &str, host: ThreadHost) -> anyhow::Result<bool> {
        Ok(self.write(
            "UPDATE codex_thread_hosts SET seen_at = clock_timestamp()
             WHERE machine_id = $1 AND external_id = $2 AND host_pid = $3 AND host_create_time = $4",
            &[&self.hub_machine, &thread, &host.pid, &host.create_time],
        ).await? == 1)
    }

    pub async fn hold_thread_for_cli(&self, thread: &str, cli: ThreadHost) -> anyhow::Result<()> {
        self.write(
            "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (machine_id, external_id) DO UPDATE
             SET host_pid = EXCLUDED.host_pid, host_create_time = EXCLUDED.host_create_time,
                 seen_at = clock_timestamp()",
            &[&self.hub_machine, &thread, &cli.pid, &cli.create_time],
        )
        .await?;
        Ok(())
    }

    /// Retire the CLI hold or a worker registration covered by its current pin.
    pub(crate) async fn retire_cli_hold(
        &self,
        thread: &str,
        cli: ThreadHost,
    ) -> anyhow::Result<()> {
        self.write(
            "DELETE FROM codex_thread_hosts h WHERE h.machine_id = $1 AND h.external_id = $2
               AND ((h.host_pid = $3 AND h.host_create_time = $4) OR EXISTS (
                 SELECT 1 FROM session_startup_marks m
                 WHERE m.machine_id = $1 AND m.source = 'codex' AND m.external_id = $2
                   AND m.cli_pid = $3 AND m.cli_create_time = $4
                 FOR UPDATE
               ))",
            &[&self.hub_machine, &thread, &cli.pid, &cli.create_time],
        )
        .await?;
        Ok(())
    }

    pub async fn unregister(&self, thread: &str, host: Option<ThreadHost>) -> anyhow::Result<()> {
        let pid = host.map(|owner| owner.pid);
        let create_time = host.map(|owner| owner.create_time);
        self.write(
            "DELETE FROM codex_thread_hosts WHERE machine_id = $1 AND external_id = $2
               AND ($3::integer IS NULL OR (host_pid = $3 AND host_create_time = $4))",
            &[&self.hub_machine, &thread, &pid, &create_time],
        )
        .await?;
        Ok(())
    }

    /// Run one write behind the pool's write fence and count the rows it changed.
    async fn write(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> anyhow::Result<u64> {
        Ok(self
            .pool
            .transaction(None, async |txn| txn.execute(statement, params).await)
            .await?)
    }
}

impl TryFrom<WorkerHost> for ThreadHost {
    type Error = std::num::TryFromIntError;

    fn try_from(host: WorkerHost) -> Result<Self, Self::Error> {
        Ok(Self {
            pid: i32::try_from(host.pid)?,
            create_time: host.create_time,
        })
    }
}

/// The shared-worker claim's registry over the hub's rows. Each write is the single
/// compare-and-swap statement above. A stored pid no process can have is no host.
impl ThreadHostRegistry for ThreadHosts<'_> {
    fn thread_host<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<WorkerHost>, DispatchError>> {
        Box::pin(async move {
            let stored = ThreadHosts::thread_host(self, key.external_id)
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            Ok(stored.and_then(|host| {
                Some(WorkerHost {
                    pid: u32::try_from(host.pid).ok()?,
                    create_time: host.create_time,
                })
            }))
        })
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        host: WorkerHost,
        displaced: Option<WorkerHost>,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move {
            let host = ThreadHost::try_from(host).map_err(|_| DispatchError::SeamUnavailable)?;
            let displaced = displaced
                .map(ThreadHost::try_from)
                .transpose()
                .map_err(|_| DispatchError::SeamUnavailable)?;
            ThreadHosts::register(self, key.external_id, host, displaced)
                .await
                .map_err(|_| DispatchError::SeamUnavailable)
        })
    }

    fn refresh<'a>(
        &'a self,
        key: StartupKey<'a>,
        host: WorkerHost,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move {
            let host = ThreadHost::try_from(host).map_err(|_| DispatchError::SeamUnavailable)?;
            ThreadHosts::refresh(self, key.external_id, host)
                .await
                .map_err(|_| DispatchError::SeamUnavailable)
        })
    }

    fn unregister<'a>(
        &'a self,
        key: StartupKey<'a>,
        host: WorkerHost,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let host = ThreadHost::try_from(host).map_err(|_| DispatchError::SeamUnavailable)?;
            ThreadHosts::unregister(self, key.external_id, Some(host))
                .await
                .map_err(|_| DispatchError::SeamUnavailable)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::PoolSettings;
    use gobby_test_support::database::start_run_database;
    use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};

    use super::*;

    #[test]
    fn thread_host_transitions_require_the_exact_owner() -> anyhow::Result<()> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
        anyhow::ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let database = start_run_database(&guard)?;
        let mut admin = connect_readwrite_without_grant(database.url())?;
        admin.batch_execute(
            "CREATE TABLE codex_thread_hosts (
                machine_id text NOT NULL, external_id text NOT NULL, host_pid integer NOT NULL,
                host_create_time double precision NOT NULL,
                seen_at timestamptz NOT NULL DEFAULT clock_timestamp(),
                PRIMARY KEY (machine_id, external_id));
             CREATE TABLE session_startup_marks (
                machine_id text NOT NULL, source text NOT NULL, external_id text NOT NULL,
                cli_pid integer, cli_create_time double precision,
                PRIMARY KEY (machine_id, source, external_id));
             GRANT SELECT, INSERT, UPDATE ON session_startup_marks TO gobby_daemon_runtime;
             GRANT SELECT, INSERT, UPDATE, DELETE ON codex_thread_hosts TO gobby_daemon_runtime;",
        )?;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-codex-thread-host-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub = ThreadHosts::new(&pool, "fixture-hub");
                let other = ThreadHosts::new(&pool, "fixture-other");
                let thread = "fixture-thread";
                let first = ThreadHost {
                    pid: 21,
                    create_time: 100.25,
                };
                let reused_pid = ThreadHost {
                    create_time: 200.25,
                    ..first
                };
                assert!(!hub.refresh(thread, first).await?);
                assert!(hub.register(thread, first, None).await?, "first owner wins");
                assert_eq!(hub.thread_host(thread).await?, Some(first));
                assert_eq!(other.thread_host(thread).await?, None);
                assert!(hub.refresh(thread, first).await?);
                assert!(!hub.register(thread, reused_pid, None).await?);
                assert!(!hub.refresh(thread, reused_pid).await?);
                hub.unregister(thread, Some(reused_pid)).await?;
                assert_eq!(hub.thread_host(thread).await?, Some(first));
                assert!(hub.register(thread, reused_pid, Some(first)).await?);
                assert_eq!(hub.thread_host(thread).await?, Some(reused_pid));
                hub.hold_thread_for_cli(thread, first).await?;
                assert!(!hub.refresh(thread, reused_pid).await?);
                assert_eq!(hub.thread_host(thread).await?, Some(first));
                hub.unregister(thread, None).await?;
                assert_eq!(hub.thread_host(thread).await?, None);
                assert!(hub.register(thread, first, None).await?);
                let client = pool.get().await?;
                client
                    .execute(
                        "INSERT INTO session_startup_marks
                         (machine_id, source, external_id, cli_pid, cli_create_time)
                     VALUES ('fixture-hub', 'claude', $1, $2, $3)",
                        &[&thread, &reused_pid.pid, &reused_pid.create_time],
                    )
                    .await?;
                hub.retire_cli_hold(thread, reused_pid).await?;
                assert_eq!(hub.thread_host(thread).await?, Some(first));
                client
                    .execute(
                        "INSERT INTO session_startup_marks
                         (machine_id, source, external_id, cli_pid, cli_create_time)
                     VALUES ('fixture-hub', 'codex', $1, $2, $3)",
                        &[&thread, &reused_pid.pid, &reused_pid.create_time],
                    )
                    .await?;
                hub.retire_cli_hold(thread, reused_pid).await?;
                assert_eq!(hub.thread_host(thread).await?, None);
                assert!(hub.register(thread, first, None).await?);
                hub.retire_cli_hold(thread, first).await?;
                assert_eq!(hub.thread_host(thread).await?, None);
                assert!(!hub.refresh(thread, first).await?);
                Ok(())
            })
    }
}
