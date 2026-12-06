//! PostgreSQL blocker counts for cooperative lease handoff.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use gobby_core::postgres_pool::Pool;
use tokio::time::timeout;
use uuid::Uuid;

use super::ports::{BlockerCounts, Blockers, PortUnavailable};

const DB_WAIT: Duration = Duration::from_secs(5);
const AGENT_RUNS: &str = "SELECT count(*)::bigint FROM agent_runs \
    WHERE status IN ('queued','running','pending') AND machine_id = $1";
const CRON_RUNS: &str = "SELECT count(*)::bigint FROM cron_runs \
    WHERE status IN ('pending','running') AND machine_id = $1";

pub type CronCount = dyn for<'a> Fn(&'a tokio_postgres::Client, Uuid) -> BoxFuture<'a, Result<i64, PortUnavailable>>
    + Send
    + Sync;

pub struct PgBlockerCounts {
    pool: Arc<Pool>,
    cron_count: Option<Arc<CronCount>>,
}

impl PgBlockerCounts {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            cron_count: None,
        }
    }

    #[must_use]
    pub fn with_cron_count(mut self, count: Arc<CronCount>) -> Self {
        self.cron_count = Some(count);
        self
    }

    async fn count_cron(&self, machine: Uuid) -> Result<i64, PortUnavailable> {
        let Some(count) = &self.cron_count else {
            return self
                .count(CRON_RUNS, machine)
                .await
                .map_err(|_| PortUnavailable);
        };
        timeout(DB_WAIT, async {
            let client = self.pool.get().await.map_err(|_| PortUnavailable)?;
            count(&client, machine).await
        })
        .await
        .map_err(|_| PortUnavailable)?
    }

    async fn count(&self, sql: &str, machine: Uuid) -> anyhow::Result<i64> {
        timeout(DB_WAIT, async {
            let client = self.pool.get().await?;
            let row = client.query_one(sql, &[&machine]).await?;
            Ok(row.try_get(0)?)
        })
        .await?
    }
}

impl BlockerCounts for PgBlockerCounts {
    fn counts(&self, machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>> {
        let machine = Uuid::parse_str(machine_id);
        Box::pin(async move {
            let machine = machine.map_err(|_| PortUnavailable)?;
            let agent_runs = self.count(AGENT_RUNS, machine).await;
            // Read cron blockers even when the agent count failed.
            let cron_runs = self.count_cron(machine).await;
            match (agent_runs, cron_runs) {
                (Ok(agent_runs), Ok(cron_runs)) => Ok(Blockers {
                    agent_runs,
                    cron_runs,
                }),
                _ => Err(PortUnavailable),
            }
        })
    }
}
