use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use uuid::Uuid;

use super::reads::{ObserverRead, SessionRow};

/// Hub reads for the native lifecycle observers.
pub struct HubObserverReads {
    pool: Arc<Pool>,
}

impl HubObserverReads {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// Read the observer fields for the caller's verified session ID.
    pub async fn session(&self, session_id: Uuid) -> ObserverRead<SessionRow> {
        let row = self
            .pool
            .transaction(None, async |tx| {
                let rows = session_rows(
                    tx,
                    SessionSelector::SessionIds(&[session_id]),
                    RowLock::None,
                )
                .await?;
                Ok::<_, TransactionError>(rows.into_iter().next())
            })
            .await;
        match row {
            Ok(Some(row)) => ObserverRead::Available(SessionRow {
                session_type: row.session_type,
                chat_mode: row.chat_mode,
                transcript_path: row.transcript_path,
                context_used_tokens: row.context_used_tokens.map(i64::from),
                context_window: row.context_window.map(i64::from),
                parent_session_id: row.parent_session_id.map(|parent| parent.to_string()),
                terminal_context: row.terminal_context,
            }),
            Ok(None) => ObserverRead::Missing,
            Err(TransactionError::Server(error))
                if error.code().is_some_and(|code| code.code() == "57014") =>
            {
                ObserverRead::Deadline
            }
            Err(_) => ObserverRead::Unavailable,
        }
    }
}
