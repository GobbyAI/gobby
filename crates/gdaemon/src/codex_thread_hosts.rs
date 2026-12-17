//! Dormant storage seam for the hub's Codex thread owners.

use gobby_core::postgres_pool::Pool;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThreadHost {
    pub pid: i32,
    pub create_time: f64,
}

pub struct ThreadHosts<'a> {
    _pool: &'a Pool,
    _hub_machine: &'a str,
}

impl<'a> ThreadHosts<'a> {
    pub fn new(pool: &'a Pool, hub_machine: &'a str) -> Self {
        Self {
            _pool: pool,
            _hub_machine: hub_machine,
        }
    }

    pub async fn thread_host(&self, _thread: &str) -> anyhow::Result<Option<ThreadHost>> {
        Ok(None)
    }

    pub async fn register(
        &self,
        _thread: &str,
        _host: ThreadHost,
        _displaced: Option<ThreadHost>,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    pub async fn refresh(&self, _thread: &str, _host: ThreadHost) -> anyhow::Result<bool> {
        Ok(false)
    }

    pub async fn hold_thread_for_cli(&self, _thread: &str, _cli: ThreadHost) -> anyhow::Result<()> {
        Ok(())
    }

    pub async fn unregister(&self, _thread: &str, _host: Option<ThreadHost>) -> anyhow::Result<()> {
        Ok(())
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
                assert!(!hub.refresh(thread, first).await?);
                Ok(())
            })
    }
}
