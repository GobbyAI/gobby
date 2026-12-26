use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::mutate::{StatusSink, update_status_in};
use serde_json::{Value, json};

use crate::hosts::state::{StorageOwner, StorageRole};
use crate::ws_turn::{TurnHost, TurnRequest};

pub(crate) struct TurnStore {
    pool: Arc<Pool>,
    status_sink: StatusSink,
}

impl TurnStore {
    pub(crate) fn new(pool: Arc<Pool>, status_sink: Option<StatusSink>) -> Self {
        Self {
            pool,
            status_sink: status_sink.unwrap_or_else(|| Arc::new(|_| {})),
        }
    }

    pub(crate) fn bind(
        &self,
        host: &dyn TurnHost,
        request: &TurnRequest,
    ) -> Option<Arc<TurnStorage>> {
        Some(Arc::new(TurnStorage {
            owner: host.storage_owner(&request.target)?,
            pool: self.pool.clone(),
            status_sink: self.status_sink.clone(),
            session_id: request.target.session_id.clone(),
        }))
    }
}

pub(crate) struct TurnStorage {
    owner: StorageOwner,
    pool: Arc<Pool>,
    status_sink: StatusSink,
    session_id: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WriteResult {
    Written,
    Refused,
    Failed,
}

impl TurnStorage {
    pub(crate) async fn user(&self, request: &TurnRequest) -> WriteResult {
        let blocks = if request.content_blocks.is_empty() {
            json!([{"type": "text", "content": request.content}])
        } else {
            json!(request.content_blocks)
        };
        self.append(StorageRole::User, &request.content, blocks)
            .await
    }

    pub(crate) async fn assistant(&self, text: String, blocks: Vec<Value>) {
        self.append(StorageRole::Assistant, &text, Value::Array(blocks))
            .await;
    }

    async fn append(&self, role: StorageRole, text: &str, mut blocks: Value) -> WriteResult {
        normalize_history_value(&mut blocks);
        let text = if text.contains('\0') {
            std::borrow::Cow::Owned(text.replace('\0', "\u{fffd}"))
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        self.result(
            self.owner
                .append(&self.pool, role, &text, Some(&blocks))
                .await,
            "append",
        )
    }

    pub(crate) async fn status(&self, active: bool) -> WriteResult {
        let status = if active { "active" } else { "idle" };
        self.result(
            self.owner
                .write(&self.pool, async |tx, row| {
                    if row.status.as_deref() != Some(status)
                        && (active || row.status.as_deref() != Some("awaiting_handoff"))
                    {
                        update_status_in(tx, row.id, status, None, self.status_sink.clone())
                            .await?;
                    }
                    Ok(())
                })
                .await,
            status,
        )
    }

    fn result<T>(&self, result: anyhow::Result<Option<T>>, operation: &'static str) -> WriteResult {
        match result {
            Ok(Some(_)) => WriteResult::Written,
            Ok(None) => WriteResult::Refused,
            Err(error) => {
                let commit_unknown = matches!(
                    error.downcast_ref::<TransactionError>(),
                    Some(
                        TransactionError::IndeterminateCommit(_)
                            | TransactionError::IndeterminateCommitTimeout
                    )
                );
                tracing::warn!(session_id = %self.session_id, operation, commit_unknown, "Chat history write failed");
                WriteResult::Failed
            }
        }
    }
}

fn normalize_history_value(value: &mut Value) {
    match value {
        Value::String(text) if text.contains('\0') => *text = text.replace('\0', "\u{fffd}"),
        Value::Array(values) => values.iter_mut().for_each(normalize_history_value),
        Value::Object(fields) if fields.keys().any(|key| key.contains('\0')) => {
            *value = Value::String(value.to_string());
        }
        Value::Object(fields) => fields.values_mut().for_each(normalize_history_value),
        _ => {}
    }
}
