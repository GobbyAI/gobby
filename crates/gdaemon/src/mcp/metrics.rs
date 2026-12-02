//! The hub aggregate and event written for one project-bound native dispatch.

use std::future::Future;
use std::time::Duration;

use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

const UPSERT: &str = "
    INSERT INTO tool_metrics (
        id, project_id, server_name, tool_name, call_count, success_count,
        failure_count, total_latency_ms, avg_latency_ms, last_called_at
    ) VALUES ($1, $2, $3, $4, 1, $5, $6, $7::double precision, $7::double precision,
              statement_timestamp())
    ON CONFLICT (project_id, server_name, tool_name) DO UPDATE SET
        call_count = tool_metrics.call_count + 1,
        success_count = tool_metrics.success_count + EXCLUDED.success_count,
        failure_count = tool_metrics.failure_count + EXCLUDED.failure_count,
        total_latency_ms = tool_metrics.total_latency_ms + $7::double precision,
        avg_latency_ms = (tool_metrics.total_latency_ms + $7::double precision)
                         / (tool_metrics.call_count + 1),
        last_called_at = EXCLUDED.last_called_at,
        updated_at = EXCLUDED.last_called_at";

const EVENT: &str = "
    INSERT INTO metrics_events (
        event_type, project_id, session_id, server_name, name, success, latency_ms,
        result, metadata_json
    ) VALUES ('tool_call', $1, $2, $3, $4, $5, $6::double precision, NULL, NULL)";

pub(super) struct Recorder<'a> {
    pool: &'a Pool,
    project_id: Uuid,
    session_id: Result<Option<Uuid>, uuid::Error>,
}

impl<'a> Recorder<'a> {
    pub(super) fn new(pool: &'a Pool, context: &ToolContext) -> Option<Self> {
        let project = context.project_id.as_deref()?;
        let Ok(project_id) = Uuid::parse_str(project) else {
            tracing::warn!(target: "gobby.mcp", "native tool metrics require a project UUID");
            return None;
        };
        Some(Self {
            pool,
            project_id,
            session_id: context
                .session_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose(),
        })
    }

    pub(super) async fn record(self, server: &str, tool: &str, success: bool, elapsed: Duration) {
        let latency = elapsed.as_secs_f64() * 1000.0;
        let id = Uuid::new_v4();
        let succeeded = i32::from(success);
        let failed = i32::from(!success);
        let project = self.project_id;
        let aggregate = self.pool.transaction(None, async |txn| {
            txn.execute(
                UPSERT,
                &[&id, &project, &server, &tool, &succeeded, &failed, &latency],
            )
            .await
        });
        write(server, tool, "aggregate", aggregate).await;

        let Ok(session) = self.session_id else {
            tracing::warn!(target: "gobby.mcp", server, tool, "native tool event requires a session UUID");
            return;
        };
        let event = self.pool.transaction(None, async |txn| {
            txn.execute(
                EVENT,
                &[&project, &session, &server, &tool, &success, &latency],
            )
            .await
        });
        write(server, tool, "event", event).await;
    }
}

async fn write(
    server: &str,
    tool: &str,
    metric: &str,
    transaction: impl Future<Output = Result<u64, TransactionError>>,
) {
    match tokio::time::timeout(WRITE_TIMEOUT, transaction).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(target: "gobby.mcp", server, tool, metric, %error, "native tool metrics write failed");
        }
        Err(_) => {
            tracing::warn!(target: "gobby.mcp", server, tool, metric, "native tool metrics write timed out");
        }
    }
}
