use std::path::Path;

use gobby_core::{
    postgres_pool::Pool,
    session_variables::{SessionVariableMutation, mutate_in},
};
use gobby_ingress::handlers::agent::grok_pending::state::{
    BRIEFING_VARIABLE, DELIVERY_VARIABLE, GROK_PENDING_KEYS, PendingState, TURN_CONTEXT_VARIABLE,
};
use gobby_ingress::seams::HandlerError;
use gobby_projects::user_document::read_user_profile;
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::super::admission::StartRow;
use super::StartEffect;

pub trait UserProfileReader: Sync {
    fn read(&self) -> StartEffect<'_, String>;
}

/// The user profile a session start seeds, read from the hub's files owner.
pub(crate) struct HubProfile<'a>(pub(crate) &'a Path);

impl UserProfileReader for HubProfile<'_> {
    fn read(&self) -> StartEffect<'_, String> {
        Box::pin(async move {
            read_user_profile(self.0)
                .await
                .map_err(|message| HandlerError::SeamUnavailable { message })
        })
    }
}

pub async fn seed_user_profile(
    pool: &Pool,
    row: &StartRow,
    reader: &dyn UserProfileReader,
) -> Result<(), HandlerError> {
    let content = match reader.read().await {
        Ok(content) => content,
        Err(_) => {
            tracing::warn!(session = %row.id, "could not read SessionStart profile");
            String::new()
        }
    };
    write_variables(pool, row, &[("user_profile_content", json!(content))]).await
}

pub async fn prepare_context_loss(pool: &Pool, row: &StartRow) -> Result<(), HandlerError> {
    update_variables(pool, row, &["handoff_source"], |variables| {
        variables.remove("handoff_source").is_some()
    })
    .await
}

pub async fn reset_agent_context(pool: &Pool, row: &StartRow) -> Result<(), HandlerError> {
    write_variables(
        pool,
        row,
        &[
            ("_agent_context_injected", Value::Bool(false)),
            ("_agent_context_rehydrate_pending", Value::Bool(true)),
        ],
    )
    .await
}

pub async fn persist_task_context(
    pool: &Pool,
    row: &StartRow,
    text: &str,
) -> Result<(), HandlerError> {
    write_variables(pool, row, &[("task_context", json!(text))]).await
}

pub async fn stamp_compact_notification(
    pool: &Pool,
    row: &StartRow,
    received_at: OffsetDateTime,
) -> Result<(), HandlerError> {
    let timestamp =
        received_at
            .format(&Rfc3339)
            .map_err(|error| HandlerError::SeamUnavailable {
                message: format!("SessionStart compact notification time: {error}"),
            })?;
    write_variables(
        pool,
        row,
        &[("compact_notification_started_at", json!(timestamp))],
    )
    .await
}

async fn write_variables(
    pool: &Pool,
    row: &StartRow,
    updates: &[(&str, Value)],
) -> Result<(), HandlerError> {
    let keys: Vec<_> = updates.iter().map(|(key, _)| *key).collect();
    update_variables(pool, row, &keys, |variables| {
        let mut changed = false;
        for (key, value) in updates {
            if variables.get(*key) != Some(value) {
                variables.insert((*key).to_owned(), value.clone());
                changed = true;
            }
        }
        changed
    })
    .await
}

pub(in crate::hook_handlers) async fn clear_queued_context(
    pool: &Pool,
    row: &StartRow,
) -> Result<(), HandlerError> {
    update_variables(pool, row, GROK_PENDING_KEYS, |variables| {
        let mut changed = false;
        for key in GROK_PENDING_KEYS {
            let Some(value) = variables.get(*key) else {
                continue;
            };
            let input = Map::from_iter([((*key).to_owned(), value.clone())]);
            let Ok(state) = PendingState::from_variables(&input) else {
                continue;
            };
            let emptied = match *key {
                BRIEFING_VARIABLE if !state.briefing.pending().is_empty() => Some(json!([])),
                TURN_CONTEXT_VARIABLE if !state.turn_context.pending().is_empty() => {
                    Some(json!([]))
                }
                DELIVERY_VARIABLE
                    if state
                        .delivery
                        .is_some_and(|item| !item.components.pending().is_empty()) =>
                {
                    Some(Value::Null)
                }
                _ => None,
            };
            if let Some(value) = emptied {
                variables.insert((*key).to_owned(), value);
                changed = true;
            }
        }
        changed
    })
    .await
}

pub(in crate::hook_handlers) async fn update_variables(
    pool: &Pool,
    row: &StartRow,
    keys: &[&str],
    update: impl FnOnce(&mut Map<String, Value>) -> bool + Send,
) -> Result<(), HandlerError> {
    let lock = SessionVariableMutation { session_id: row.id };
    let provider = row.source.as_str();
    pool.transaction(Some(&lock), async |tx| {
        let bound = tx
            .query_opt(
                "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
               AND external_id = $4 AND source = $5 FOR SHARE",
                &[
                    &row.id,
                    &row.machine_id,
                    &row.project_id,
                    &row.external_id,
                    &provider,
                ],
            )
            .await?;
        if bound.is_some() {
            mutate_in(tx, row.id, keys, false, |variables| ((), update(variables))).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|error| HandlerError::SeamUnavailable {
        message: format!("SessionStart context variable storage: {error}"),
    })
}
