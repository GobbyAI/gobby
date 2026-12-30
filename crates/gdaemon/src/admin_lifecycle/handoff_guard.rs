//! PostgreSQL fence between handoff staging and daemon shutdown.

use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::tokio_postgres::Row;
use futures_util::future::BoxFuture;
use gobby_core::postgres_pool::{DedicatedSession, Pool};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::ports::{GuardRefusal, HandoffGuard, HandoffGuardPort, HeldLease, PortUnavailable};

const DB_WAIT: Duration = Duration::from_secs(5);
const LIVE_FOR: time::Duration = time::Duration::minutes(30);
const PENDING_HANDOFFS: &str = "
    SELECT s.seq_num, s.id, s.project_id, p.name AS project_name,
           v.variables -> 'set_handoff_pending' ->> 'attempt_id' AS attempt_id,
           v.variables -> 'set_handoff_pending' ->> 'dispatch_started_at' AS dispatch_started_at,
           v.variables -> 'set_handoff_pending' ->> 'created_at' AS created_at
      FROM sessions s JOIN session_variables v ON v.session_id = s.id
      LEFT JOIN projects p ON p.id = s.project_id
     WHERE s.machine_id = $1
       AND jsonb_typeof(v.variables -> 'set_handoff_pending') = 'object'
       AND v.variables -> 'set_handoff_pending' -> 'clear_session' = 'false'::jsonb
       AND s.status NOT IN ('expired', 'deleted')
     ORDER BY s.seq_num";

pub struct PgHandoffGuard {
    pool: Arc<Pool>,
}

impl PgHandoffGuard {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    async fn try_hold(&self, machine_id: &str) -> Result<HandoffGuard, GuardRefusal> {
        let session = HeldHandoff(
            timeout(DB_WAIT, self.pool.dedicated_session())
                .await
                .map_err(|_| GuardRefusal::Unavailable)?
                .map_err(|_| GuardRefusal::Unavailable)?,
        );
        let blocked = session.preflight(machine_id).await.map_err(|error| {
            tracing::warn!(target: "gobby.daemon", "handoff guard unavailable: {error:#}");
            GuardRefusal::Unavailable
        })?;
        if let Some(message) = blocked {
            session
                .statement("ROLLBACK")
                .await
                .map_err(|_| GuardRefusal::Unavailable)?;
            return Err(GuardRefusal::Blocked(message));
        }
        Ok(HandoffGuard::new(Box::new(session)))
    }
}

impl HandoffGuardPort for PgHandoffGuard {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        let machine_id = machine_id.to_owned();
        Box::pin(async move { self.try_hold(&machine_id).await })
    }
}

// A dedicated session discards its physical connection on drop. Cancellation or an ambiguous
// transaction outcome therefore cannot return a connection with an open transaction to the pool.
struct HeldHandoff(DedicatedSession);

impl HeldHandoff {
    async fn statement(&self, sql: &str) -> anyhow::Result<()> {
        timeout(DB_WAIT, self.0.simple_query(sql)).await??;
        Ok(())
    }

    async fn preflight(&self, machine_id: &str) -> anyhow::Result<Option<String>> {
        let machine = Uuid::parse_str(machine_id)?;
        self.statement("BEGIN").await?;
        self.statement("SET LOCAL idle_in_transaction_session_timeout = 0")
            .await?;
        let key = format!("gobby:handoff-shutdown:{machine_id}");
        let rows = timeout(
            DB_WAIT,
            self.0.query(
                "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0)) AS acquired",
                &[&key],
            ),
        )
        .await??;
        let acquired = rows
            .first()
            .map(|row| row.try_get::<_, bool>("acquired"))
            .transpose()?
            .unwrap_or(false);
        if !acquired {
            return Ok(Some(
                "Handoff staging or another shutdown is in progress".into(),
            ));
        }

        let rows = timeout(DB_WAIT, self.0.query(PENDING_HANDOFFS, &[&machine])).await??;
        let cutoff = OffsetDateTime::now_utc() - LIVE_FOR;
        let mut blocked = Vec::new();
        for row in rows {
            let label = session_label(&row)?;
            let attempt: Option<&str> = row.try_get("attempt_id")?;
            let attempt = attempt
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown attempt");
            let label = format!("{label} ({attempt})");
            let dispatched: Option<&str> = row.try_get("dispatch_started_at")?;
            let created: Option<&str> = row.try_get("created_at")?;
            if let Some(moved_at) = dispatched
                .or(created)
                .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
                && moved_at <= cutoff
            {
                tracing::warn!(target: "gobby.daemon", %moved_at, "Ignoring stale set_handoff marker in {label}; get_handoff still reads it after the restart");
            } else {
                blocked.push(label);
            }
        }
        Ok((!blocked.is_empty()).then(|| format!(
            "Unresolved set_handoff in session(s) {}. Wait for delivery and get_handoff acknowledgment before stopping the daemon.",
            blocked.join(", "),
        )))
    }
}

fn session_label(row: &Row) -> anyhow::Result<String> {
    let Some(seq) = row.try_get::<_, Option<i32>>("seq_num")? else {
        return Ok(row.try_get::<_, Uuid>("id")?.to_string());
    };
    let name: Option<&str> = row.try_get("project_name")?;
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        Ok(format!("{name}#{seq}"))
    } else {
        let project: Uuid = row.try_get("project_id")?;
        Ok(format!("{project}#{seq}"))
    }
}

impl HeldLease for HeldHandoff {
    // The lock ends with its transaction, and the transaction ends with this connection.
    fn still_held(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async { self.statement("SELECT 1").await.is_ok() })
    }

    fn release(
        self: Box<Self>,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        Box::pin(async move {
            timeout_at(deadline, self.0.simple_query("COMMIT"))
                .await
                .map_err(|_| PortUnavailable)?
                .map_err(|_| PortUnavailable)?;
            Ok(())
        })
    }
}
