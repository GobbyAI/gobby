//! The startup gate's request checks, and on the isolated test hub the gate itself against the
//! real lease. Every hub case has its own temporary home, so its token and its prefix
//! `gobby-hub-{token}-` are its own, and it names its stand-in predecessors under that prefix
//! only. The hub cases run in nextest's serial database group and hold the lease fixtures' key.

use super::*;

/// A token no hub case uses; the checks below never reach a statement.
const TOKEN: &str = "0123456789abcdef";

fn request<'a>(
    token: &'a str,
    exclude_family: Option<&'a str>,
    deadline: Duration,
) -> GateRequest<'a> {
    GateRequest {
        token,
        exclude_family,
        deadline,
    }
}

#[test]
fn empty_successor_name_refused() {
    for (token, family) in [("", None), (TOKEN, Some(""))] {
        let refused = request(token, family, GATE_DEADLINE).validate();
        assert!(
            matches!(refused, Err(GateError::Failed(_))),
            "token {token:?} with family {family:?} is refused before any statement: {refused:?}"
        );
    }
    assert_eq!(
        request(TOKEN, Some("gobby-hub-successor"), GATE_DEADLINE).validate(),
        Ok(()),
        "a named family is accepted"
    );
    assert_eq!(request(TOKEN, None, GATE_DEADLINE).validate(), Ok(()));
}

#[test]
fn zero_or_nan_budget_refused() {
    // A Duration is never NaN; the non-finite budget is one past what the clock represents.
    for deadline in [Duration::ZERO, Duration::MAX] {
        let refused = request(TOKEN, None, deadline).validate();
        assert!(
            matches!(refused, Err(GateError::Failed(_))),
            "a {deadline:?} deadline is refused before any statement: {refused:?}"
        );
    }
}

/// The isolated hub fixture the gate and supervisor hub cases share.
pub(crate) mod hub {
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use futures_util::FutureExt as _;
    use gobby_core::deployment::{deployment_token, hub_application_prefix};
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::write_fence::WriteFence;
    use gobby_test_support::hub_guard::{DbUrlError, database_url_with_env};
    use tokio::time::{Instant, sleep, timeout};
    use tokio_postgres::{Client, NoTls};
    use uuid::Uuid;

    use crate::lease::{ActiveDaemonLease, LeaseMode};

    /// The key every worktree's lease and lifecycle fixtures hold on the one test hub: the lease
    /// is database-wide, so no two of them may hold it at once.
    const FIXTURE_KEY: &str = "SELECT pg_advisory_lock(hashtext('gdaemon-lease-tests'), 1)";

    /// One open session on the hub and its pid.
    pub(crate) struct Session {
        pub(crate) client: Client,
        pub(crate) pid: i32,
        driver: tokio::task::JoinHandle<()>,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.driver.abort();
        }
    }

    /// One hub case: the admin session holding the fixture key, a scratch schema with the
    /// lease's table, and a temporary home whose token names the case's prefix.
    pub(crate) struct Hub {
        pub(crate) admin: Session,
        url: String,
        pool_url: String,
        schema: String,
        pub(crate) home: tempfile::TempDir,
        pub(crate) token: String,
    }

    impl Hub {
        /// `gobby-hub-{token}-`.
        pub(crate) fn prefix(&self) -> String {
            hub_application_prefix(&self.token)
        }

        /// The case's scratch schema.
        pub(crate) fn schema(&self) -> &str {
            &self.schema
        }

        /// A gdaemon pool over the case's schema.
        pub(crate) fn pool(&self, application_name: &str) -> Result<Arc<Pool>> {
            Ok(Arc::new(self.unshared_pool(application_name)?))
        }

        /// A gdaemon pool over the case's schema, armed with `fence` before its first use.
        pub(crate) fn armed_pool(
            &self,
            application_name: &str,
            fence: WriteFence,
        ) -> Result<Arc<Pool>> {
            Ok(Arc::new(
                self.unshared_pool(application_name)?.with_fence(fence),
            ))
        }

        fn unshared_pool(&self, application_name: &str) -> Result<Pool> {
            Ok(Pool::build(
                &self.pool_url,
                PoolSettings {
                    max_size: 4,
                    application_name: application_name.to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?)
        }

        /// A new, unacquired lease of this case's deployment.
        pub(crate) fn lease(&self) -> Result<ActiveDaemonLease> {
            let machine = format!("gate-fixture-{}", &Uuid::new_v4().simple().to_string()[..8]);
            ActiveDaemonLease::new(
                self.pool("gobby-gdaemon-gate-fixture")?,
                &machine,
                &self.token,
                LeaseMode::Standalone,
            )
        }

        /// A session named `name` on the hub's test database.
        pub(crate) async fn session(&self, name: &str) -> Result<Session> {
            let mut config: tokio_postgres::Config = self.url.parse()?;
            config.application_name(name);
            let (client, connection) = config.connect(NoTls).await?;
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            let pid = client
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .try_get(0)?;
            Ok(Session {
                client,
                pid,
                driver,
            })
        }

        /// A stand-in predecessor named under the case's own prefix.
        pub(crate) async fn predecessor(&self, suffix: &str) -> Result<Session> {
            let name = format!("{}{suffix}", self.prefix());
            self.session(&name).await
        }

        /// Whether `pid` is still a backend of the test database.
        pub(crate) async fn alive(&self, pid: i32) -> Result<bool> {
            Ok(self
                .admin
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
                    &[&pid],
                )
                .await?
                .try_get(0)?)
        }

        /// Waits up to five seconds for `pid` to leave `pg_stat_activity`; true once it has.
        pub(crate) async fn gone_within(&self, pid: i32) -> Result<bool> {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                if !self.alive(pid).await? {
                    return Ok(true);
                }
                sleep(Duration::from_millis(50)).await;
            }
            Ok(false)
        }

        /// The pid of the backend named exactly `application_name`, if one is connected.
        pub(crate) async fn pid_named(&self, application_name: &str) -> Result<Option<i32>> {
            Ok(self
                .admin
                .client
                .query_opt(
                    "SELECT pid FROM pg_stat_activity WHERE application_name = $1 \
                     AND datname = current_database()",
                    &[&application_name],
                )
                .await?
                .map(|row| row.try_get(0))
                .transpose()?)
        }

        /// The pids of every backend named under the case's prefix, by pid.
        pub(crate) async fn prefixed(&self) -> Result<Vec<i32>> {
            self.admin
                .client
                .query(
                    "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
                     AND application_name LIKE $1 ORDER BY pid",
                    &[&format!("{}%", self.prefix())],
                )
                .await?
                .iter()
                .map(|row| Ok(row.try_get(0)?))
                .collect()
        }

        /// The holders of the transaction or session advisory lock on the 64-bit `key`.
        pub(crate) async fn fence_holders(&self, key: i64) -> Result<Vec<i32>> {
            self.admin
                .client
                .query(
                    "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
                     AND objsubid = 1 AND database = (SELECT oid FROM pg_database \
                     WHERE datname = current_database()) \
                     AND ((classid::bigint << 32) | objid::bigint) = $1 ORDER BY pid",
                    &[&key],
                )
                .await?
                .iter()
                .map(|row| Ok(row.try_get(0)?))
                .collect()
        }

        /// The holders of the lease's session advisory lock on this database.
        pub(crate) async fn lease_holders(&self) -> Result<Vec<i32>> {
            self.admin
                .client
                .query(
                    "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
                     AND objsubid = 2 AND database = (SELECT oid FROM pg_database \
                     WHERE datname = current_database()) \
                     AND classid = hashtext($1)::oid AND objid = hashtext(current_database())::oid \
                     ORDER BY pid",
                    &[&crate::lease::NAMESPACE],
                )
                .await?
                .iter()
                .map(|row| Ok(row.try_get(0)?))
                .collect()
        }

        /// Terminates the case's own lease session, found by its exact, per-instance name.
        #[cfg(unix)]
        pub(crate) async fn terminate_own_lease_session(&self, lease_name: &str) -> Result<i32> {
            ensure!(
                lease_name.starts_with(crate::lease::APPLICATION_PREFIX),
                "only the case's own lease session is terminated: {lease_name}"
            );
            let pid = self
                .pid_named(lease_name)
                .await?
                .context("the case's lease session is connected")?;
            let terminated: bool = self
                .admin
                .client
                .query_one("SELECT pg_terminate_backend($1, 5000)", &[&pid])
                .await?
                .try_get(0)?;
            ensure!(
                terminated,
                "the lease session {pid} terminated within 5 seconds"
            );
            Ok(pid)
        }
    }

    /// The test hub's URL, or None after a skip line when `DATABASE_URL` is unset.
    #[allow(clippy::print_stderr)]
    fn test_url() -> Option<String> {
        match database_url_with_env(&|name| std::env::var(name).ok()) {
            Ok(url) => Some(url),
            Err(DbUrlError::Unset) => {
                eprintln!("skipped: DATABASE_URL is not set");
                None
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Runs `case` on the hub under the fixture key, in a scratch schema dropped afterwards.
    #[allow(clippy::print_stderr)]
    pub(crate) async fn hub_case(case: impl AsyncFnOnce(&Hub) -> Result<()>) -> Result<()> {
        let Some(url) = test_url() else {
            return Ok(());
        };
        ensure!(
            std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
            "gate hub cases require GOBBY_TEST_PROTECT=1"
        );
        let home = tempfile::tempdir()?;
        let token = deployment_token(home.path());
        let mut admin_config: tokio_postgres::Config = url.parse()?;
        admin_config.application_name(format!("gdaemon-lease-fixture:{}", std::process::id()));
        let (client, connection) = admin_config.connect(NoTls).await?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        let pid = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .try_get(0)?;
        let admin = Session {
            client,
            pid,
            driver,
        };
        timeout(
            Duration::from_secs(300),
            admin.client.simple_query(FIXTURE_KEY),
        )
        .await
        .context("the lease fixture key stayed held for 300 s")??;
        let schema = format!("test_rust_gate_{}", Uuid::new_v4().simple());
        admin
            .client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; GRANT USAGE ON SCHEMA {schema} TO gobby_daemon_runtime; \
                 CREATE TABLE {schema}.deployment_runtime (deployment_token text PRIMARY KEY, \
                 fencing_epoch bigint NOT NULL, grant_signing_secret text NOT NULL, \
                 epoch_updated_at timestamptz NOT NULL)"
            ))
            .await?;
        let separator = if url.contains('?') { '&' } else { '?' };
        let hub = Hub {
            admin,
            pool_url: format!("{url}{separator}options=-csearch_path%3D{schema}"),
            url,
            schema,
            home,
            token,
        };
        let outcome = std::panic::AssertUnwindSafe(case(&hub))
            .catch_unwind()
            .await;
        let cleanup = hub
            .admin
            .client
            .batch_execute(&format!("DROP SCHEMA {} CASCADE", hub.schema))
            .await;
        drop(hub);
        match outcome {
            Ok(result) => {
                cleanup?;
                result
            }
            Err(panic) => {
                if let Err(error) = cleanup {
                    eprintln!("gate hub case cleanup failed: {error}");
                }
                std::panic::resume_unwind(panic)
            }
        }
    }
}

/// The gate against the real lease on the test hub.
mod on_hub {
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Result;
    use gobby_core::deployment::terminal_fence_key;
    use tokio::time::timeout;

    use super::hub::hub_case;
    use super::*;

    /// A short deadline that still leaves one attempt (an attempt needs 11 s of budget).
    const SHORT: Duration = Duration::from_secs(12);

    #[tokio::test]
    async fn stale_hub_backend_is_terminated() -> Result<()> {
        hub_case(async |hub| {
            let predecessor = hub.predecessor("stale").await?;
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");

            let severed = sever_predecessors(&mut lease, request(&hub.token, None, SHORT)).await;

            assert_eq!(severed, Ok(()), "the gate severs and commits");
            assert!(
                hub.gone_within(predecessor.pid).await?,
                "the stale predecessor {} is terminated",
                predecessor.pid
            );
            assert!(lease.heartbeat().await.is_ok(), "the lease is still held");
            lease.release().await
        })
        .await
    }

    #[tokio::test]
    async fn fence_held_past_deadline_fails() -> Result<()> {
        hub_case(async |hub| {
            let predecessor = hub.predecessor("behind-the-fence").await?;
            let holder = hub.session("gdaemon-gate-fixture-fence-holder").await?;
            let key = terminal_fence_key(&hub.token);
            holder
                .client
                .query_one("SELECT pg_advisory_lock($1)", &[&key])
                .await?;
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");

            let severed = sever_predecessors(&mut lease, request(&hub.token, None, SHORT)).await;

            let message = match &severed {
                Err(GateError::Failed(message)) => message.clone(),
                other => panic!("a held fence fails the gate past its deadline: {other:?}"),
            };
            assert!(
                message.starts_with("Predecessor fence deadline expired ("),
                "Python's text: {message}"
            );
            // The pass before the exclusive wait ends the hub-named predecessor it sees; the
            // fence holder outside the prefix still fails the gate, so nothing is admitted.
            assert!(
                hub.gone_within(predecessor.pid).await?,
                "the visible predecessor is terminated before the fence wait"
            );
            assert!(
                hub.alive(holder.pid).await?,
                "the holder outside the prefix is never terminated"
            );
            lease.release().await
        })
        .await
    }

    #[tokio::test]
    async fn fence_key_is_derived_not_read() -> Result<()> {
        hub_case(async |hub| {
            // Another deployment's fence never holds this one's gate.
            let other = hub.session("gdaemon-gate-fixture-other-fence").await?;
            other
                .client
                .query_one(
                    "SELECT pg_advisory_lock($1)",
                    &[&terminal_fence_key("fedcba9876543210")],
                )
                .await?;
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");
            let severed = sever_predecessors(&mut lease, request(&hub.token, None, SHORT)).await;
            assert_eq!(severed, Ok(()), "another token's fence is not this gate's");

            // This deployment's fence, derived from the token, holds it, and the failure names
            // the derived key.
            let key = terminal_fence_key(&hub.token);
            let holder = hub.session("gdaemon-gate-fixture-own-fence").await?;
            holder
                .client
                .query_one("SELECT pg_advisory_lock($1)", &[&key])
                .await?;
            let severed = sever_predecessors(&mut lease, request(&hub.token, None, SHORT)).await;
            let message = match &severed {
                Err(GateError::Failed(message)) => message.clone(),
                other => panic!("the derived fence holds the gate: {other:?}"),
            };
            assert!(
                message.contains(&format!("fence_key={key}")),
                "the failure names the derived key {key}: {message}"
            );
            lease.release().await
        })
        .await
    }

    #[tokio::test]
    async fn gdaemon_pools_are_not_terminated() -> Result<()> {
        hub_case(async |hub| {
            let predecessor = hub.predecessor("pool").await?;
            let pool = hub.pool("gobby-gdaemon-gate-fixture-serve")?;
            let checked_out = pool.get().await?;
            let pool_pid: i32 = checked_out
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .try_get(0)?;
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");
            let lease_pid = hub
                .pid_named(lease.application_name())
                .await?
                .expect("the lease session is connected");

            let severed = sever_predecessors(&mut lease, request(&hub.token, None, SHORT)).await;

            assert_eq!(severed, Ok(()), "the gate severs and commits");
            assert!(
                hub.gone_within(predecessor.pid).await?,
                "the predecessor is gone"
            );
            assert!(
                hub.alive(pool_pid).await?,
                "the gdaemon pool's backend survives"
            );
            assert!(hub.alive(lease_pid).await?, "the lease session survives");
            drop(checked_out);
            lease.release().await
        })
        .await
    }

    #[tokio::test]
    async fn no_hub_connection_precedes_gate() -> Result<()> {
        hub_case(async |hub| {
            let predecessor = hub.predecessor("predecessor").await?;
            // The connections a start has open when its gate runs, in either form: a gdaemon
            // pool, a gcore one-off client (the no-worker hub step's connector) and the lease.
            let pool = hub.pool("gobby-gdaemon-gate-fixture-serve")?;
            let checked_out = pool.get().await?;
            let url = std::env::var("DATABASE_URL")?;
            let (opened, opened_rx) = std::sync::mpsc::channel::<()>();
            let (close, close_rx) = std::sync::mpsc::channel::<()>();
            let one_off = std::thread::spawn(move || -> Result<()> {
                let client = gobby_core::postgres::connect_readwrite_without_grant(&url)?;
                let _ = opened.send(());
                let _ = close_rx.recv();
                drop(client);
                Ok(())
            });
            let _ = opened_rx.recv_timeout(Duration::from_secs(10));
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");
            // At the attempt's start, before any termination, every prefixed backend is visible.
            let pause = Arc::new(GatePause::at(PausePoint::Start));

            let seen = {
                let gate = sever_with(
                    &mut lease,
                    request(&hub.token, None, SHORT),
                    Some(Arc::clone(&pause)),
                );
                tokio::pin!(gate);
                let reached = timeout(Duration::from_secs(10), async {
                    tokio::select! {
                        _ = pause.reached() => true,
                        _ = &mut gate => false,
                    }
                })
                .await
                .unwrap_or(false);
                let seen = hub.prefixed().await?;
                pause.resume();
                if reached {
                    let _ = timeout(Duration::from_secs(20), &mut gate).await;
                }
                assert!(
                    reached,
                    "the gate reached its pause before its first termination"
                );
                seen
            };

            assert_eq!(
                seen,
                vec![predecessor.pid],
                "no connection of the start is named under its prefix when the gate runs"
            );
            let _ = close.send(());
            let _ = one_off.join();
            drop(checked_out);
            lease.release().await
        })
        .await
    }

    #[tokio::test]
    async fn gate_runs_on_the_lease_session() -> Result<()> {
        hub_case(async |hub| {
            let _predecessor = hub.predecessor("lease-session").await?;
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");
            let lease_name = lease.application_name().to_owned();
            let key = terminal_fence_key(&hub.token);
            let pause = Arc::new(GatePause::default());

            let (reached, fence, held) = {
                let gate = sever_with(
                    &mut lease,
                    request(&hub.token, None, SHORT),
                    Some(Arc::clone(&pause)),
                );
                tokio::pin!(gate);
                let reached = timeout(Duration::from_secs(10), async {
                    tokio::select! {
                        _ = pause.reached() => true,
                        _ = &mut gate => false,
                    }
                })
                .await
                .unwrap_or(false);
                let fence = hub.fence_holders(key).await?;
                let held = hub.lease_holders().await?;
                pause.resume();
                if reached {
                    let _ = timeout(Duration::from_secs(20), &mut gate).await;
                }
                (reached, fence, held)
            };

            assert!(reached, "the gate reached its pause holding the fence");
            let lease_pid = hub.pid_named(&lease_name).await?;
            assert_eq!(fence.len(), 1, "one backend holds the fence: {fence:?}");
            assert_eq!(
                held, fence,
                "the fence and the lease lock are held by one backend"
            );
            assert_eq!(
                fence.first().copied(),
                lease_pid,
                "that backend is the lease's session, {lease_name}"
            );
            lease.release().await
        })
        .await
    }

    #[tokio::test]
    async fn gate_timeouts_are_local_to_its_transaction() -> Result<()> {
        hub_case(async |hub| {
            let mut lease = hub.lease()?;
            assert!(lease.try_acquire().await?, "the case acquires the lease");
            let lock_default = lease.session_setting("lock_timeout").await?;

            let inside = lease
                .run_fenced(
                    Duration::from_millis(6_000),
                    Duration::from_millis(5_000),
                    |transaction, _fence| {
                        Box::pin(async move {
                            let row = transaction
                                .query_one(
                                    "SELECT current_setting('statement_timeout'), \
                                     current_setting('lock_timeout')",
                                    &[],
                                )
                                .await?;
                            Ok::<_, tokio_postgres::Error>((
                                row.try_get::<_, String>(0)?,
                                row.try_get::<_, String>(1)?,
                            ))
                        })
                    },
                )
                .await;

            assert!(
                matches!(&inside, Ok((statement, lock)) if statement == "6s" && lock == "5s"),
                "the fenced transaction runs under its own timeouts: {inside:?}"
            );
            assert_eq!(
                lease.session_setting("statement_timeout").await?,
                "5s",
                "the lease session's statement timeout is back after COMMIT"
            );
            assert_eq!(
                lease.session_setting("lock_timeout").await?,
                lock_default,
                "the lease session's lock timeout is back after COMMIT"
            );
            assert!(
                lease.heartbeat().await.is_ok(),
                "the next heartbeat succeeds"
            );
            lease.release().await
        })
        .await
    }
}
