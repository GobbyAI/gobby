use std::sync::Arc;

use gobby_chat::hosts::ChatHosts;
use gobby_chat::ws_config::{
    AttachedConfig, ChatMode, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, IdleUpdate,
    ManagedTerminal, PersonaDelivery, WorktreeSelector,
};
use gobby_chat::ws_heartbeat::caller_permits;
use gobby_chat::ws_turn::{TurnEnd, TurnHost, TurnIdentity};
use gobby_core::admission::Caller;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_sessions::mutate::{SessionLock, StatusSink, allocate_sequence, update_status_in};
use gobby_sessions::register::web_chat_bootstrap_id;
use gobby_templates::{Definition, resolve_definition};
use gobby_terminals::composer_ledger::ComposerLedger;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::context_route::ChatOwner;
use super::persona;
use super::stored::persist_mode;
use crate::wake_host::TerminalRoute;

pub(super) struct ConfigPorts {
    pool: Arc<Pool>,
    machine: Uuid,
    hosts: Arc<ChatHosts>,
    terminal: Option<Arc<dyn TerminalRoute>>,
    status: StatusSink,
    composer: Option<Arc<Mutex<ComposerLedger>>>,
}

impl ConfigPorts {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        hosts: Arc<ChatHosts>,
        terminal: Option<Arc<dyn TerminalRoute>>,
        status: StatusSink,
        composer: Option<Arc<Mutex<ComposerLedger>>>,
    ) -> Self {
        Self {
            pool,
            machine,
            hosts,
            terminal,
            status,
            composer,
        }
    }

    async fn live_target(
        &self,
        caller: &Caller,
        conversation: &str,
    ) -> Result<TurnIdentity, ConfigError> {
        let target = self
            .hosts
            .resolve(conversation, None)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(denied)?;
        if !caller_permits(caller, Some(&target.project_id), Some(&target.session_id)) {
            return Err(denied());
        }
        Ok(target)
    }

    async fn stored_effect(
        &self,
        caller: &Caller,
        session: &str,
        effect: StoredEffect<'_>,
    ) -> Result<(), ConfigError> {
        let id = session.parse::<Uuid>().map_err(|_| denied())?;
        let fence = self.pool.capture_fence();
        if !fence.is_armed_for(&self.pool) {
            return Err(unavailable());
        }
        let applied = fence
            .scope(self.pool.fenced_transaction(None, async |tx| {
                let Some(row) = session_for_config(tx, id, self.machine).await? else {
                    return Ok::<_, anyhow::Error>(false);
                };
                let owner = ChatOwner {
                    session: id,
                    project: row.get("project_id"),
                    machine: self.machine,
                };
                if !permits(caller, owner.project, id) {
                    return Ok(false);
                }
                if let StoredEffect::Idle(IdleUpdate::Project { project_id, .. }) = effect {
                    let Ok(project) = project_id.parse::<Uuid>() else {
                        return Ok(false);
                    };
                    if !permits(caller, project, id) {
                        return Ok(false);
                    }
                    if project != owner.project {
                        // The project sequence lock precedes the session variable and row locks.
                        tx.acquire_lock(&SessionLock::Sequence(project)).await?;
                    }
                }
                let terminal = matches!(effect, StoredEffect::Mode { attached: true, .. })
                    && row.get::<_, &str>("session_type") == "terminal";
                if terminal {
                    // Attached terminal sessions can set their own chat mode too. Take only their variable lock.
                    tx.acquire_lock(&gobby_core::session_variables::SessionVariableMutation {
                        session_id: id,
                    })
                    .await?;
                    let scoped = tx.query_opt(
                    "SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3
                       AND session_type = 'terminal' AND status = ANY($4) FOR NO KEY UPDATE",
                    &[&id, &owner.project, &self.machine, &&TERMINAL_OWNER_STATUSES[..]],
                ).await?;
                    if scoped.is_none() {
                        return Ok(false);
                    }
                } else {
                    let Some(row) = owner.lock(tx).await? else {
                        return Ok(false);
                    };
                    if !row
                        .get::<_, Option<&str>>("status")
                        .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
                    {
                        return Ok(false);
                    }
                }
                match effect {
                    StoredEffect::Mode { mode, attached } => {
                        let row_type =
                            attached.then_some(if terminal { "terminal" } else { "web_chat" });
                        return Ok(persist_mode(tx, owner, mode, row_type).await?);
                    }
                    StoredEffect::Idle(update) => {
                        if !persist_idle(tx, caller, owner, update).await? {
                            return Ok(false);
                        }
                        update_status_in(tx, id, "idle", None, self.status.clone()).await?;
                    }
                }
                Ok(true)
            }))
            .await
            .map_err(|_: anyhow::Error| unavailable())?;
        if applied { Ok(()) } else { Err(denied()) }
    }
}

#[derive(Clone, Copy)]
enum StoredEffect<'a> {
    Idle(IdleUpdate<'a>),
    Mode { mode: ChatMode, attached: bool },
}

fn permits(caller: &Caller, project: Uuid, session: Uuid) -> bool {
    caller_permits(
        caller,
        Some(&project.to_string()),
        Some(&session.to_string()),
    )
}

fn permits_project(caller: &Caller, project: Option<Uuid>) -> bool {
    let session = match caller {
        Caller::Agent(scope) => Some(scope.session_id.as_str()),
        Caller::BrowserConfined(scope) => scope.session_id.as_deref(),
        _ => None,
    };
    let project = project.map(|project| project.to_string());
    caller_permits(caller, project.as_deref(), session)
}

async fn session_for_config(
    tx: &Transaction<'_>,
    session: Uuid,
    machine: Uuid,
) -> Result<Option<tokio_postgres::Row>, TransactionError> {
    tx.query_opt(
        "SELECT project_id, source, chat_mode, session_type FROM sessions WHERE id = $1
           AND machine_id = $2 AND session_type IN ('web_chat', 'terminal') AND status IS DISTINCT FROM 'deleted'",
        &[&session, &machine],
    ).await
}

async fn persist_idle(
    tx: &Transaction<'_>,
    caller: &Caller,
    owner: ChatOwner,
    update: IdleUpdate<'_>,
) -> anyhow::Result<bool> {
    match update {
        IdleUpdate::Status => {}
        IdleUpdate::Provider(provider) => {
            if !gobby_chat::ws_config::supported_provider(provider) {
                return Ok(false);
            }
            tx.execute(
                "UPDATE sessions SET external_id = CASE WHEN source <> $2 THEN $3 ELSE external_id END,
                    source = $2, updated_at = now() WHERE id = $1",
                &[&owner.session, &provider, &web_chat_bootstrap_id()],
            ).await?;
        }
        IdleUpdate::Project {
            project_id,
            workspace_generation,
        } => {
            let Ok(project) = project_id.parse::<Uuid>() else {
                return Ok(false);
            };
            let Ok(generation) = i32::try_from(workspace_generation) else {
                return Ok(false);
            };
            if !permits(caller, project, owner.session)
                || tx
                    .query_opt(
                        "SELECT 1 FROM projects WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
                        &[&project],
                    )
                    .await?
                    .is_none()
            {
                return Ok(false);
            }
            let sequence = if project == owner.project {
                None
            } else {
                Some(allocate_sequence(tx, project).await?)
            };
            let changed = tx.execute(
                "UPDATE sessions SET project_id = $2, workspace_generation = $3,
                    workspace_path = CASE WHEN project_id <> $2 THEN NULL ELSE workspace_path END,
                    approved_tools_json = CASE WHEN project_id <> $2 THEN NULL ELSE approved_tools_json END,
                    external_id = CASE WHEN project_id <> $2 THEN $4 ELSE external_id END,
                    seq_num = COALESCE($5, seq_num), updated_at = now()
                 WHERE id = $1 AND workspace_generation <= $3",
                &[&owner.session, &project, &generation, &web_chat_bootstrap_id(), &sequence],
            ).await?;
            return Ok(changed == 1);
        }
        IdleUpdate::Worktree {
            path,
            workspace_generation,
        } => {
            let Ok(generation) = i32::try_from(workspace_generation) else {
                return Ok(false);
            };
            if tx.query_opt(
                "SELECT 1 FROM worktrees WHERE machine_id = $1 AND project_id = $2 AND worktree_path = $3
                   AND status = 'active' FOR SHARE", &[&owner.machine, &owner.project, &path],
            ).await?.is_none() {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE sessions SET workspace_path = $2, workspace_generation = $3, updated_at = now()
                  WHERE id = $1 AND workspace_generation <= $3",
                &[&owner.session, &path, &generation],
            ).await?;
            return Ok(changed == 1);
        }
    }
    Ok(true)
}

fn denied() -> ConfigError {
    ConfigError {
        code: "FORBIDDEN",
        message: "Chat configuration target is unavailable".into(),
    }
}

fn unavailable() -> ConfigError {
    ConfigError {
        code: "ERROR",
        message: "Chat configuration is unavailable".into(),
    }
}

impl ConfigHost for ConfigPorts {
    fn attached<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async move {
            let Ok(session) = session_id.parse::<Uuid>() else {
                return Ok(None);
            };
            self.pool.transaction(None, async |tx| {
                let Some(row) = session_for_config(tx, session, self.machine).await? else { return Ok(None) };
                let project = row.get("project_id");
                if !permits(caller, project, session) { return Ok(None) }
                let terminal = if row.get::<_, &str>("session_type") == "terminal" {
                    let active = tx.query_opt(
                        "SELECT id, backend FROM terminals WHERE session_id = $1 AND project_id = $2
                           AND machine_id = $3 AND state = 'live' ORDER BY updated_at DESC, id LIMIT 1",
                        &[&session, &project, &self.machine],
                    ).await?;
                    Some(match active {
                        Some(row) if row.get::<_, &str>("backend") == "native" => ManagedTerminal::Native(row.get::<_, Uuid>("id").to_string()),
                        Some(_) => ManagedTerminal::OtherBackend,
                        None => ManagedTerminal::Missing,
                    })
                } else { None };
                Ok(Some(AttachedConfig {
                    project_id: project.to_string(),
                    provider: Some(row.get("source")),
                    mode: row.get::<_, Option<&str>>("chat_mode").and_then(ChatMode::parse),
                    terminal,
                }))
            }).await.map_err(|_: TransactionError| unavailable())
        })
    }

    fn worktree<'a>(
        &'a self,
        caller: &'a Caller,
        project_id: Option<&'a str>,
        selector: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        Box::pin(async move {
            let project = project_id
                .map(str::parse::<Uuid>)
                .transpose()
                .map_err(|_| denied())?;
            if project.is_some() && !permits_project(caller, project) {
                return Err(denied());
            }
            let (id, path) = match selector {
                WorktreeSelector::Id(id) => (Some(id.parse::<Uuid>().map_err(|_| denied())?), None),
                WorktreeSelector::Path(path) => (None, Some(path)),
            };
            let row = self.pool.transaction(None, async |tx| {
                tx.query_opt(
                    "SELECT project_id, worktree_path, branch_name FROM worktrees WHERE machine_id = $1
                       AND status = 'active' AND ($2::uuid IS NULL OR project_id = $2)
                       AND (id = $3 OR worktree_path = $4)",
                    &[&self.machine, &project, &id, &path],
                ).await
            }).await.map_err(|_: TransactionError| unavailable())?.ok_or_else(denied)?;
            if !permits_project(caller, Some(row.get("project_id"))) {
                return Err(denied());
            }
            Ok(ConfigWorktree {
                path: row.try_get("worktree_path").map_err(|_| unavailable())?,
                branch: row.try_get("branch_name").map_err(|_| unavailable())?,
            })
        })
    }

    fn validate_agent<'a>(
        &'a self,
        caller: &'a Caller,
        project_id: Option<&'a str>,
        provider: Option<&'a str>,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            let project = project_id
                .map(str::parse::<Uuid>)
                .transpose()
                .map_err(|_| denied())?;
            if !permits_project(caller, project) {
                return Err(denied());
            }
            if name == "default" {
                return Ok(());
            }
            let allowed = self.pool.transaction(None, async |tx| {
                let definition = resolve_definition(tx, name, project).await.map_err(anyhow::Error::msg)?;
                Ok::<_, anyhow::Error>(matches!(definition, Definition::Found(found) if found.enabled
                    && found.body.normalized()["provider"].as_str().is_none_or(|selected| {
                        selected == "inherit" || provider.is_none_or(|provider| provider == selected)
                    })))
            }).await.map_err(|_: anyhow::Error| unavailable())?;
            if allowed { Ok(()) } else { Err(denied()) }
        })
    }

    fn apply<'a>(
        &'a self,
        caller: &'a Caller,
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            match effect {
                ConfigEffect::CancelTurn { conversation_id } => {
                    self.live_target(caller, conversation_id).await?;
                }
                ConfigEffect::StopConversation { conversation_id } => {
                    let target = self.live_target(caller, conversation_id).await?;
                    self.hosts
                        .end(&target, TurnEnd::Reset)
                        .await
                        .map_err(|_| unavailable())?;
                }
                ConfigEffect::SyncLiveMode {
                    conversation_id,
                    mode,
                } => {
                    let target = self.live_target(caller, conversation_id).await?;
                    self.hosts.sync_live_mode(&target, mode).await;
                }
                ConfigEffect::ReleasePlanAsRequestChanges { conversation_id } => {
                    let target = self.live_target(caller, conversation_id).await?;
                    self.hosts.release_plan_as_changes(&target).await;
                }
                ConfigEffect::PersistIdle { session_id, update } => {
                    self.stored_effect(caller, session_id, StoredEffect::Idle(update))
                        .await?;
                }
                ConfigEffect::PersistModeVariables { session_id, mode } => {
                    self.stored_effect(
                        caller,
                        session_id,
                        StoredEffect::Mode {
                            mode,
                            attached: false,
                        },
                    )
                    .await?;
                }
                ConfigEffect::PersistAttachedMode { session_id, mode } => {
                    self.stored_effect(
                        caller,
                        session_id,
                        StoredEffect::Mode {
                            mode,
                            attached: true,
                        },
                    )
                    .await?;
                }
            }
            Ok(())
        })
    }

    fn dispatch_persona<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
        terminal_id: &'a str,
        name: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        let Some(route) = self.terminal.as_deref() else {
            return Box::pin(async { PersonaDelivery::Failed });
        };
        Box::pin(persona::dispatch(
            persona::Ports {
                pool: &self.pool,
                machine: self.machine,
                route,
                composer: self.composer.as_ref(),
            },
            caller,
            session_id,
            terminal_id,
            name,
        ))
    }
}
