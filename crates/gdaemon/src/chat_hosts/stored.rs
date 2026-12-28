use std::{path::PathBuf, sync::Arc};

use gobby_ai::{AiState, llm::endpoint_prepare};
use gobby_chat::hosts::ports::{HostPorts, StoredChat};
use gobby_chat::ws_config::{ChatMode, LiveConfig};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_sessions::approval_policy::{
    normalize_approved_tool_keys, normalize_stored_approval_key,
};
use gobby_sessions::chat_rows;
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::context_route::{self, ChatOwner, UNAVAILABLE};

pub(super) struct StoredPorts {
    pool: Arc<Pool>,
    machine: Uuid,
    config: watch::Receiver<ConfigEpoch>,
    status: StatusSink,
    ai: Option<Arc<AiState>>,
}

impl StoredPorts {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        config: watch::Receiver<ConfigEpoch>,
        status: StatusSink,
        ai: Option<Arc<AiState>>,
    ) -> Self {
        Self {
            pool,
            machine,
            config,
            status,
            ai,
        }
    }

    async fn read_chat(&self, session: Uuid) -> Result<Option<StoredChat>, TransactionError> {
        self.pool
            .transaction(None, async |tx| {
                let Some(row) = tx
                    .query_opt(
                        "SELECT project_id FROM sessions WHERE id = $1 AND machine_id = $2
                   AND session_type = 'web_chat' AND status IS DISTINCT FROM 'deleted'",
                        &[&session, &self.machine],
                    )
                    .await?
                else {
                    return Ok(None);
                };
                let project = row.try_get::<_, Uuid>(0).map_err(RowError::from)?;
                let Some((row, cleared)) = chat_rows::read_for_prepare(tx, session, project)
                    .await?
                    .filter(|(row, _)| {
                        row.machine_id == self.machine && row.status.as_deref() != Some("deleted")
                    })
                else {
                    return Ok(None);
                };
                let root = project_root(tx, &row).await?;
                let approvals = row
                    .approved_tools_json
                    .as_ref()
                    .and_then(Value::as_array)
                    .map(|keys| normalize_approved_tool_keys(keys.iter().filter_map(Value::as_str)))
                    .unwrap_or_default();
                Ok(Some(StoredChat {
                    target: TurnIdentity {
                        conversation_id: session.to_string(),
                        project_id: project.to_string(),
                        session_id: session.to_string(),
                    },
                    config: LiveConfig {
                        mode: row
                            .chat_mode
                            .as_deref()
                            .and_then(ChatMode::parse)
                            .unwrap_or_default(),
                        provider: Some(row.source),
                        workspace_generation: u64::try_from(row.workspace_generation)
                            .unwrap_or_default(),
                        agent_name: None,
                    },
                    model: row.model,
                    project_root: root,
                    approved_tools: approvals.into_iter().collect(),
                    ended: !row
                        .status
                        .as_deref()
                        .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status)),
                    cleared_external_id: cleared.then_some(row.external_id),
                }))
            })
            .await
    }
}

async fn project_root(
    tx: &Transaction<'_>,
    row: &SessionRow,
) -> Result<Option<PathBuf>, TransactionError> {
    let root = if let Some(path) = &row.workspace_path {
        tx.query_opt(
            "SELECT worktree_path FROM worktrees WHERE project_id = $1 AND machine_id = $2
                AND worktree_path = $3 AND status = 'active'",
            &[&row.project_id, &row.machine_id, path],
        )
        .await?
    } else {
        tx.query_opt(
            "SELECT root_path FROM project_checkouts WHERE project_id = $1 AND machine_id = $2
                ORDER BY root_path LIMIT 1",
            &[&row.project_id, &row.machine_id],
        )
        .await?
    };
    root.map(|root| {
        root.try_get::<_, String>(0)
            .map(PathBuf::from)
            .map_err(RowError::from)
    })
    .transpose()
    .map_err(Into::into)
}

pub(super) async fn persist_mode(
    tx: &Transaction<'_>,
    owner: ChatOwner,
    mode: ChatMode,
    row_type: Option<&str>,
) -> Result<bool, SessionVariableError> {
    let wire_mode = mode.as_str();
    if let Some(row_type) = row_type {
        let changed = tx
            .execute(
                "UPDATE sessions SET chat_mode = $2, updated_at = now()
             WHERE id = $1 AND machine_id = $3 AND project_id = $4 AND session_type = $5",
                &[
                    &owner.session,
                    &wire_mode,
                    &owner.machine,
                    &owner.project,
                    &row_type,
                ],
            )
            .await?;
        if changed == 0 {
            return Ok(false);
        }
    }
    let mut keys = vec!["chat_mode", "mode_level"];
    let reset_directive = row_type.is_some() && mode != ChatMode::Plan;
    if reset_directive {
        keys.push("plan_skill_directive_delivered")
    }
    mutate_in(tx, owner.session, &keys, false, |variables| {
        variables.insert("chat_mode".into(), json!(wire_mode));
        variables.insert("mode_level".into(), json!(mode.level()));
        if reset_directive {
            variables.insert("plan_skill_directive_delivered".into(), json!(false));
        }
        ((), true)
    })
    .await?;
    Ok(true)
}

impl HostPorts for StoredPorts {
    fn read<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            let Ok(session) = conversation.parse() else {
                return Ok(None);
            };
            if session_hint.is_some_and(|hint| hint != conversation) {
                return Ok(None);
            }
            self.read_chat(session)
                .await
                .map_err(|_| UNAVAILABLE.into())
        })
    }

    fn activate<'a>(
        &'a self,
        target: &'a TurnIdentity,
        cleared_external_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            let Some(owner) = ChatOwner::from_turn(target, self.machine) else {
                return Ok(false);
            };
            let fence = self.pool.capture_fence();
            if !fence.is_armed_for(&self.pool) {
                return Err(UNAVAILABLE.into());
            }
            fence
                .scope(self.pool.fenced_transaction(None, async |tx| {
                    if owner.lock(tx).await?.is_none() {
                        return Ok(false);
                    }
                    chat_rows::activate(
                        tx,
                        owner.session,
                        owner.project,
                        cleared_external_id,
                        self.status.clone(),
                    )
                    .await
                }))
                .await
                .map_err(|_: TransactionError| UNAVAILABLE.into())
        })
    }

    fn clear<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            let Some(owner) = ChatOwner::from_turn(target, self.machine) else {
                return Ok(false);
            };
            let fence = self.pool.capture_fence();
            if !fence.is_armed_for(&self.pool) {
                return Err(UNAVAILABLE.into());
            }
            fence
                .scope(self.pool.fenced_transaction(None, async |tx| {
                    if owner.lock(tx).await?.is_none() {
                        return Ok(false);
                    }
                    chat_rows::clear(tx, owner.session, owner.project, self.status.clone()).await
                }))
                .await
                .map_err(|_: TransactionError| UNAVAILABLE.into())
        })
    }

    fn persist_approval<'a>(
        &'a self,
        target: &'a TurnIdentity,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let owner = ChatOwner::from_turn(target, self.machine).ok_or(UNAVAILABLE)?;
            let key = normalize_stored_approval_key(key);
            let fence = self.pool.capture_fence();
            if key.is_empty() || !fence.is_armed_for(&self.pool) {
                return Err(UNAVAILABLE.into());
            }
            let approved = fence
                .scope(self.pool.fenced_transaction(None, async |tx| {
                    if owner.lock(tx).await?.is_none() {
                        return Ok(false);
                    }
                    chat_rows::approve(tx, owner.session, owner.project, &key).await
                }))
                .await
                .map_err(|_: TransactionError| UNAVAILABLE)?;
            if approved {
                Ok(())
            } else {
                Err(UNAVAILABLE.into())
            }
        })
    }

    fn global_rules(&self) -> Option<Value> {
        self.config
            .borrow()
            .active_values
            .get("tool_approvals.global_rules")
            .cloned()
    }

    fn set_context_route<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let owner = ChatOwner::from_turn(target, self.machine).ok_or(UNAVAILABLE)?;
            let fence = self.pool.capture_fence();
            if !fence.is_armed_for(&self.pool) {
                return Err(UNAVAILABLE.into());
            }
            fence
                .scope(async {
                    let row = self
                        .read_chat(owner.session)
                        .await
                        .map_err(|_| UNAVAILABLE)?
                        .filter(|row| row.target == *target)
                        .ok_or(UNAVAILABLE)?;
                    let provider = row.config.provider.as_deref().ok_or(UNAVAILABLE)?;
                    let context = match provider {
                        // Claude's launch and switch path already settled the route.
                        "claude" => return Ok(()),
                        "codex" => {
                            endpoint_prepare::observe_selected(
                                self.ai.as_deref(),
                                &self.machine.to_string(),
                                model,
                            )
                            .await?
                        }
                        _ => None,
                    };
                    context_route::settle(&self.pool, owner, provider, context).await
                })
                .await
        })
    }

    fn plan_timed_out<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let owner = ChatOwner::from_turn(target, self.machine).ok_or(UNAVAILABLE)?;
            let fence = self.pool.capture_fence();
            if !fence.is_armed_for(&self.pool) {
                return Err(UNAVAILABLE.into());
            }
            let saved = fence
                .scope(self.pool.fenced_transaction(None, async |tx| {
                    let Some(row) = owner.lock(tx).await? else {
                        return Ok::<_, SessionVariableError>(false);
                    };
                    if !row
                        .get::<_, Option<&str>>("status")
                        .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
                    {
                        return Ok(false);
                    }
                    persist_mode(tx, owner, ChatMode::Plan, Some("web_chat")).await
                }))
                .await
                .map_err(|_| UNAVAILABLE)?;
            if saved {
                Ok(())
            } else {
                Err(UNAVAILABLE.into())
            }
        })
    }
}
