//! The caller scope `capture_output` decides in its handler (#27055). A top-level call is also
//! checked by the configured scope rule, as in Python; a nested in-process call raises no
//! `before_tool` event, so this check is its only one. The scope is the caller's own session,
//! its project, and its agent tree in either direction, as `send_keys_target_in_scope`
//! (condition_helpers_sessions.py:93-133) admits. Unlike that helper, a caller that cannot be
//! resolved is refused, and a failed read never admits.

use gobby_core::mcp::{ToolCaller, ToolContext};
use serde_json::Value;
use uuid::Uuid;

use super::{Session, TerminalService, refused};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::terminal_actor;

/// The session a capture is scoped to.
pub(super) struct Reader {
    id: Uuid,
    project_id: Option<Uuid>,
}

impl<C: WorkerChannel + Send + 'static> TerminalService<C> {
    /// The calling session, or `None` for a sessionless operator (an API key, browser or
    /// daemon-owned caller, as `terminate_terminal`'s actor match admits). A Session or Agent
    /// caller with no session, a context with no caller, and a caller session that names no
    /// row are refused `forbidden`; a failed read is the service being unavailable.
    pub(super) async fn capture_reader(&self, ctx: &ToolContext) -> Result<Option<Reader>, Value> {
        let Some(caller) = &ctx.caller else {
            return Err(refused(
                "forbidden",
                "Terminal capture requires authenticated request context",
            ));
        };
        let Some(reference) = ctx.session_id.as_deref() else {
            return match caller {
                ToolCaller::ApiKey { .. }
                | ToolCaller::Browser { .. }
                | ToolCaller::DaemonOwned { .. } => Ok(None),
                _ => Err(refused(
                    "forbidden",
                    "Terminal capture requires an agent credential's session",
                )),
            };
        };
        let not_found = || refused("forbidden", format!("Caller session {reference} not found"));
        let Ok(id) = Uuid::parse_str(reference) else {
            return Err(not_found());
        };
        let row = async {
            let client = self.pool.get().await?;
            let row = client
                .query_opt("SELECT project_id FROM sessions WHERE id = $1", &[&id])
                .await?;
            anyhow::Ok(match row {
                Some(row) => Some(row.try_get::<_, Option<Uuid>>(0)?),
                None => None,
            })
        }
        .await;
        match row {
            Ok(Some(project_id)) => Ok(Some(Reader { id, project_id })),
            Ok(None) => Err(not_found()),
            Err(_) => Err(unavailable()),
        }
    }

    /// Whether `reader` may capture `target`: the caller itself, its project (compared as
    /// optional values, as the ported helper does), or either session an ancestor of the other.
    /// Outside that scope the answer is `forbidden`, before any pane or transcript read.
    pub(super) async fn capture_admits(
        &self,
        reader: &Reader,
        target: &Session,
    ) -> Result<(), Value> {
        let outside = || {
            refused(
                "forbidden",
                format!(
                    "Session {} is outside the caller's project and agent tree",
                    target.id
                ),
            )
        };
        let Ok(target_id) = Uuid::parse_str(&target.id) else {
            return Err(outside());
        };
        if target_id == reader.id || target.project_id == reader.project_id {
            return Ok(());
        }
        match terminal_actor::related(&self.pool, reader.id, target_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(outside()),
            Err(_) => Err(unavailable()),
        }
    }
}

fn unavailable() -> Value {
    refused(
        "terminal_service_unavailable",
        "Daemon-tracked terminal service is unavailable",
    )
}
