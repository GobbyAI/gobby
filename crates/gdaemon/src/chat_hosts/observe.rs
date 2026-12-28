//! Daemon host for the dormant session observation and continuation claims.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gobby_chat::cli_attachments::{CliAttachmentError, prepare_cli_attachments};
use gobby_chat::resume_read::{CurrentChatPolicy, web_chat_policy_mismatch};
use gobby_chat::ws_config::ChatMode;
use gobby_chat::ws_observe::{
    CliDelivery, CliMessage, CliReceipt, ContinueRequest, ContinuedSession, FallbackContext,
    ObservationBinding, ObserveError, ObserveHost, ObserveMetadata, ObservedSession,
    ObservedSessionType, permits_observed_session,
};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsConnectionId;
use gobby_core::files_home::Cancel;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableTransfer;
use gobby_sessions::chat_rows::WEB_CHAT_CLEARED;
use gobby_sessions::model::{SessionRow, can_proxy_attach, session_ref};
use gobby_sessions::mutate::SessionLock;
use gobby_sessions::register::{
    WebChatRegistration, is_web_chat_bootstrap_id, register_web_chat_with_id_in,
    web_chat_bootstrap_id,
};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_terminals::repository::Terminal;
use serde_json::Value;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::session_create::{local_model, session_by_id};
use crate::websocket::broker::{BroadcastBroker, ConnectionId};

pub struct NativeObserve {
    pool: Arc<Pool>,
    machine_id: Uuid,
    policy: Arc<CurrentChatPolicy>,
    home: PathBuf,
    terminal: Arc<dyn ObserveTerminal>,
    broker: BroadcastBroker,
    released: Mutex<HashMap<Uuid, ReleasedTerminal>>,
}

/// Terminal effects owned by the daemon's terminal and messaging services.
pub trait ObserveTerminal: Send + Sync {
    /// Preserve `terminal_context` and return the tracked row that proves release.
    fn release<'a>(
        &'a self,
        source: &'a SessionRow,
        fence: &'a FenceCapture,
    ) -> BoxFut<'a, Result<Option<Terminal>, ObserveError>>;

    fn deliver<'a>(
        &'a self,
        caller: &'a Caller,
        target: &'a SessionRow,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>>;
}

pub(super) struct NativeObserveTerminal {
    pub(super) pool: Arc<Pool>,
    pub(super) terminals: crate::session_terminals::SessionTerminals,
}

impl ObserveTerminal for NativeObserveTerminal {
    fn release<'a>(
        &'a self,
        source: &'a SessionRow,
        fence: &'a FenceCapture,
    ) -> BoxFut<'a, Result<Option<Terminal>, ObserveError>> {
        Box::pin(async move {
            let recorded_terminal = source
                .terminal_context
                .as_ref()
                .and_then(|context| context.get("gobby_terminal_id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            self.terminals
                .release_for_chat(source.id, source.project_id, recorded_terminal, fence)
                .await
                .map_err(|_| unavailable())
        })
    }

    fn deliver<'a>(
        &'a self,
        caller: &'a Caller,
        target: &'a SessionRow,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>> {
        Box::pin(async move {
            let source = message
                .attached_origin
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| refused())?
                .unwrap_or(target.id);
            self.pool
                .fenced_transaction(None, async |tx| {
                    let rows = session_rows(
                        tx,
                        SessionSelector::SessionIds(&[source, target.id]),
                        RowLock::ForNoKeyUpdate,
                    )
                    .await?;
                    let allowed = |row: &SessionRow| {
                        row.project_id == target.project_id && permits(caller, row)
                    };
                    if !rows.iter().any(|row| row.id == source && allowed(row))
                        || !rows.iter().any(|row| {
                            row.id == target.id
                                && row.machine_id == target.machine_id
                                && row.session_type == "terminal"
                                && allowed(row)
                        })
                    {
                        return Err(refused().into());
                    }
                    let id = gobby_agents::messaging::mailbox::queue_web_chat_in(
                        tx,
                        source,
                        target.id,
                        message.content,
                    )
                    .await?;
                    Ok::<_, ObserveFailure>(CliReceipt {
                        message_id: id.to_string(),
                        delivery: CliDelivery::Queued,
                    })
                })
                .await
                .map_err(ObserveFailure::wire)
        })
    }
}

impl NativeObserve {
    pub fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        policy: Arc<CurrentChatPolicy>,
        home: PathBuf,
        terminal: Arc<dyn ObserveTerminal>,
        broker: BroadcastBroker,
    ) -> Self {
        Self {
            pool,
            machine_id,
            policy,
            home,
            terminal,
            broker,
            released: Mutex::default(),
        }
    }

    async fn scoped_row(
        &self,
        caller: &Caller,
        id: &str,
    ) -> Result<Option<SessionRow>, ObserveError> {
        let Ok(id) = Uuid::parse_str(id) else {
            return Ok(None);
        };
        let row = self
            .pool
            .read_snapshot::<_, TransactionError, _>(async |tx| {
                session_by_id(tx, id, RowLock::None).await
            })
            .await
            .map_err(|_| unavailable())?;
        Ok(row.filter(|row| permits(caller, row)))
    }

    async fn cli_target(
        &self,
        caller: &Caller,
        id: &str,
        origin: Option<&str>,
    ) -> Result<SessionRow, ObserveError> {
        let id = Uuid::parse_str(id).map_err(|_| refused())?;
        let origin = origin
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| refused())?;
        self.pool
            .read_snapshot(async |tx| {
                let target = session_by_id(tx, id, RowLock::None)
                    .await?
                    .filter(|row| {
                        permits(caller, row)
                            && row.session_type == "terminal"
                            && row.machine_id == self.machine_id
                    })
                    .ok_or_else(refused)?;
                if let Some(origin) = origin.filter(|origin| *origin != id) {
                    session_by_id(tx, origin, RowLock::None)
                        .await?
                        .filter(|row| permits(caller, row) && row.project_id == target.project_id)
                        .ok_or_else(refused)?;
                }
                Ok::<_, ObserveFailure>(target)
            })
            .await
            .map_err(ObserveFailure::wire)
    }

    async fn continuation_source(
        &self,
        caller: &Caller,
        id: &str,
    ) -> Result<(SessionRow, Option<&'static str>), ObserveError> {
        let id = Uuid::parse_str(id).map_err(|_| refused())?;
        self.pool
            .read_snapshot(async |tx| {
                let row = session_by_id(tx, id, RowLock::None)
                    .await?
                    .filter(|row| permits(caller, row))
                    .ok_or_else(refused)?;
                let reason = blocker(tx, id).await?;
                Ok::<_, ObserveFailure>((row, reason))
            })
            .await
            .map_err(ObserveFailure::wire)
    }

    async fn continue_scoped(
        &self,
        caller: &Caller,
        request: ContinueRequest<'_>,
    ) -> Result<ContinuedSession, ObserveError> {
        let source_id = Uuid::parse_str(request.source_session_id).map_err(|_| refused())?;
        let destination_id = Uuid::parse_str(request.conversation_id).map_err(|_| refused())?;
        let project = Uuid::parse_str(request.project_id).map_err(|_| refused())?;
        if destination_id.to_string() != request.conversation_id
            || request
                .existing_session_id
                .is_some_and(|id| id != request.conversation_id)
            || !permits_observed_session(caller, request.project_id, request.conversation_id)
        {
            return Err(refused());
        }
        let proof = {
            let mut released = self.released.lock().map_err(|_| unavailable())?;
            if released
                .get(&source_id)
                .is_some_and(|proof| &proof.caller == caller)
            {
                released.remove(&source_id)
            } else {
                None
            }
        };
        let fence = proof
            .as_ref()
            .map_or_else(|| self.pool.capture_fence(), |proof| proof.fence.clone());
        let policy = (self.policy)();
        fence.scope(self.pool.fenced_transaction(None, async |tx| {
            if tx.query_opt("SELECT id FROM projects WHERE id = $1 AND deleted_at IS NULL FOR SHARE", &[&project]).await?.is_none() {
                return Err(refused().into());
            }
            let source = session_by_id(tx, source_id, RowLock::None).await?
                .filter(|row| permits(caller, row) && row.project_id == project)
                .ok_or_else(refused)?;
            let in_place = source.session_type == "terminal";
            if in_place && (source_id != destination_id || source.machine_id != self.machine_id
                || !proof.as_ref().is_some_and(|proof| proof.matches_owner(&source)))
            {
                return Err(refused().into());
            }
            let source_provider = source.source.as_str();
            let provider = request.provider.unwrap_or(source_provider);
            let model = request.model.or(source.model.as_deref());
            let mode_name = request.chat_mode.or(source.chat_mode.as_deref());
            let mode = mode_name.and_then(ChatMode::parse);
            let mode_name = mode.and(mode_name);
            let is_local = local_model(provider, model);
            let destination = session_by_id(tx, destination_id, RowLock::None).await?;
            match &destination {
                Some(row) if !eligible_destination(row, caller, project, self.machine_id, in_place) => {
                    return Err(refused().into());
                }
                None if request.existing_session_id.is_some() => return Err(refused().into()),
                _ => {}
            }
            if let Some(reason) = blocker(tx, source_id).await? {
                return Err(resume_blocked(reason).into());
            }
            if in_place {
                tx.acquire_lock(&SessionLock::Registration {
                    external_id: &source.external_id,
                    source: source_provider,
                    session_type: "terminal",
                }).await?;
            }
            if destination.is_none() {
                register_web_chat_with_id_in(tx, destination_id, WebChatRegistration {
                    machine_id: self.machine_id,
                    project_id: project,
                    source: provider,
                    model,
                    is_local,
                    sandbox_policy_hash: &policy,
                }).await?;
            }
            let ids = [source_id, destination_id];
            tx.acquire_lock(&SessionVariableTransfer::new(ids)).await?;
            // The stronger source lock fences concurrent child inserts during conversion.
            let lock = if in_place { RowLock::ForUpdate } else { RowLock::ForNoKeyUpdate };
            let rows = session_rows(tx, SessionSelector::SessionIds(&ids), lock).await?;
            let current = rows.iter().find(|row| row.id == source_id)
                .filter(|row| permits(caller, row) && row.project_id == project
                    && row.session_type == source.session_type && row.machine_id == source.machine_id
                    && row.source == source.source && row.external_id == source.external_id)
                .ok_or_else(refused)?;
            let target = rows.iter().find(|row| row.id == destination_id)
                .filter(|row| eligible_destination(row, caller, project, self.machine_id, in_place))
                .ok_or_else(refused)?;
            if in_place {
                // A bind takes the source lock before the terminal lock and must
                // recheck the new session type before attaching after conversion.
                if tx.query_opt(
                    "SELECT id FROM terminals WHERE session_id = $1
                       AND state IN ('pending', 'live', 'orphaned') LIMIT 1",
                    &[&source_id],
                ).await?.is_some() {
                    return Err(refused().into());
                }
                let proof = proof.as_ref().filter(|proof| proof.matches_owner(current))
                    .ok_or_else(refused)?;
                if !crate::session_terminals::verify_chat_release(
                    tx, &proof.terminal, current.id, current.project_id, current.machine_id,
                ).await.map_err(|_| unavailable())? {
                    return Err(refused().into());
                }
            }
            let resume_candidate = in_place && current.source == provider
                && !current.external_id.trim().is_empty()
                && !is_web_chat_bootstrap_id(&current.external_id)
                && proof.as_ref().is_some_and(|proof| proof.transcript_available
                    && proof.transcript_path == current.transcript_path);
            let resumed = resume_candidate && tx.query_one(
                "SELECT NOT EXISTS (SELECT 1 FROM session_variables WHERE session_id = $1
                    AND (variables -> $2::text) IS NOT NULL)",
                &[&source_id, &WEB_CHAT_CLEARED],
            ).await?.try_get::<_, bool>(0).map_err(TransactionError::from)?;
            let resume_notice = (current.source == provider && web_chat_policy_mismatch(current, &policy))
                .then(|| "This chat was created under a different sandbox policy. Continue it in a new chat.".into());
            let parent = if source_id == destination_id { target.parent_session_id } else { Some(source_id) };
            let external = (!resumed && destination.is_some()).then(web_chat_bootstrap_id);
            let changed = tx.execute(
                "UPDATE sessions SET source = $1, model = $2, chat_mode = COALESCE($3, chat_mode),
                    reasoning_effort = COALESCE($4, reasoning_effort),
                    parent_session_id = $5, is_local = $6, status = 'active', session_type = 'web_chat',
                    terminal_context = CASE WHEN $7 THEN '{}'::jsonb ELSE terminal_context END,
                    sandbox_enabled = FALSE, sandbox_policy_hash = $8,
                    external_id = COALESCE($14, external_id),
                    updated_at = NOW()
                 WHERE id = $9 AND project_id = $10 AND machine_id = $11
                    AND session_type = $12 AND status IS DISTINCT FROM 'deleted'
                    AND NOT EXISTS (SELECT 1 FROM agent_runs WHERE parent_session_id = $13
                        AND status IN ('pending', 'running'))
                    AND NOT EXISTS (SELECT 1 FROM pipeline_executions WHERE session_id = $13
                        AND status IN ('pending', 'running', 'waiting_approval'))",
                &[&provider, &model, &mode_name, &request.reasoning_effort, &parent, &is_local,
                  &in_place, &policy.as_ref(), &destination_id, &project, &self.machine_id,
                  &target.session_type, &source_id, &external],
            ).await?;
            if changed == 0 {
                return Err(refused().into());
            }
            Ok::<_, ObserveFailure>(ContinuedSession {
                session_id: destination_id.to_string(),
                reference: session_ref(target),
                provider: Some(provider.into()),
                model: model.map(str::to_owned),
                reasoning_effort: request.reasoning_effort.map(str::to_owned),
                mode,
                resumed,
                resume_notice,
                injected_context: if resumed { None } else { fallback(current, request.fallback_context) },
            })
        })).await.map_err(ObserveFailure::wire)
    }
}

#[cfg(test)]
#[path = "observe/tests.rs"]
mod tests;

fn unavailable() -> ObserveError {
    ObserveError {
        code: "ERROR",
        message: "Session observation unavailable".into(),
    }
}

fn refused() -> ObserveError {
    ObserveError {
        code: "FORBIDDEN",
        message: "Session is outside the caller's scope".into(),
    }
}

fn permits(caller: &Caller, row: &SessionRow) -> bool {
    row.status.as_deref() != Some("deleted")
        && permits_observed_session(caller, &row.project_id.to_string(), &row.id.to_string())
}

#[derive(Debug)]
struct ObserveFailure(ObserveError);

impl ObserveFailure {
    fn wire(self) -> ObserveError {
        self.0
    }
}

impl From<ObserveError> for ObserveFailure {
    fn from(error: ObserveError) -> Self {
        Self(error)
    }
}

impl From<TransactionError> for ObserveFailure {
    fn from(error: TransactionError) -> Self {
        if matches!(&error, TransactionError::Server(error)
            if error.code() == Some(&SqlState::UNIQUE_VIOLATION))
        {
            return Self(refused());
        }
        tracing::warn!(
            class = error.log_class(),
            "Session observation storage operation failed"
        );
        Self(unavailable())
    }
}

struct ReleasedTerminal {
    caller: Caller,
    fence: FenceCapture,
    terminal: Terminal,
    machine: Uuid,
    project: Uuid,
    provider: String,
    external_id: String,
    terminal_context: Option<Value>,
    transcript_path: Option<String>,
    transcript_available: bool,
}

struct AttachmentCancellation(Arc<Cancel>);

impl Drop for AttachmentCancellation {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl ReleasedTerminal {
    async fn from_released_row(
        row: &SessionRow,
        caller: Caller,
        fence: FenceCapture,
        terminal: Terminal,
    ) -> Self {
        let transcript_available = match &row.transcript_path {
            Some(path) => tokio::fs::metadata(path)
                .await
                .is_ok_and(|entry| entry.is_file()),
            None => true,
        };
        Self {
            caller,
            fence,
            terminal,
            machine: row.machine_id,
            project: row.project_id,
            provider: row.source.clone(),
            external_id: row.external_id.clone(),
            terminal_context: row.terminal_context.clone(),
            transcript_path: row.transcript_path.clone(),
            transcript_available,
        }
    }

    fn matches_owner(&self, row: &SessionRow) -> bool {
        self.machine == row.machine_id
            && self.project == row.project_id
            && self.provider == row.source
            && self.external_id == row.external_id
            && self.terminal_context == row.terminal_context
    }
}

async fn blocker(tx: &Transaction<'_>, id: Uuid) -> Result<Option<&'static str>, TransactionError> {
    let row = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM agent_runs WHERE parent_session_id = $1
            AND status IN ('pending', 'running')),
          EXISTS (SELECT 1 FROM pipeline_executions WHERE session_id = $1
            AND status IN ('pending', 'running', 'waiting_approval'))",
            &[&id],
        )
        .await?;
    if row.try_get(0)? {
        Ok(Some("session has a pending or running agent"))
    } else if row.try_get(1)? {
        Ok(Some("session has an active pipeline"))
    } else {
        Ok(None)
    }
}

fn resume_blocked(reason: &str) -> ObserveError {
    ObserveError {
        code: "RESUME_BLOCKED",
        message: format!("Cannot resume session: {reason}"),
    }
}

fn eligible_destination(
    row: &SessionRow,
    caller: &Caller,
    project: Uuid,
    machine: Uuid,
    terminal: bool,
) -> bool {
    permits(caller, row)
        && row.project_id == project
        && row.machine_id == machine
        && row.session_type == if terminal { "terminal" } else { "web_chat" }
}

fn fallback(source: &SessionRow, mode: FallbackContext) -> Option<String> {
    let summary = source
        .summary_markdown
        .as_ref()
        .filter(|text| !text.trim().is_empty());
    let handoff = source
        .handoff_markdown
        .as_ref()
        .filter(|text| !text.trim().is_empty());
    match mode {
        FallbackContext::Auto => summary.or(handoff),
        FallbackContext::Summary => summary,
        FallbackContext::Handoff => handoff,
        FallbackContext::None => None,
    }
    .cloned()
}

fn selectors(binding: Option<&ObservationBinding>) -> Vec<String> {
    let Some(binding) = binding else {
        return Vec::new();
    };
    let mut events = vec![format!("session_message:session_id={}", binding.session_id)];
    if let Some(external) = &binding.external_id {
        events.push(format!("hook_event:session_id={external}"));
    }
    events
}

fn count<T: TryInto<u64>>(value: Option<T>) -> Option<u64> {
    value.and_then(|value| value.try_into().ok())
}

async fn observed(
    tx: &Transaction<'_>,
    row: SessionRow,
    machine_id: Uuid,
) -> Result<ObservedSession, TransactionError> {
    let live = tx
        .query_one(
            "SELECT (SELECT variables FROM session_variables WHERE session_id = $1),
                (SELECT agent_name FROM agent_runs WHERE id = $2)",
            &[&row.id, &row.agent_run_id],
        )
        .await?;
    let variables: Option<Value> = live.try_get(0)?;
    let text = |keys: &[&str]| {
        let variables = variables.as_ref()?;
        keys.iter()
            .find_map(|key| {
                variables
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            })
            .map(str::to_owned)
    };
    let mode_level = variables
        .as_ref()
        .and_then(|value| value.get("mode_level"))
        .and_then(Value::as_u64);
    let mode = match mode_level {
        Some(0) => Some("plan"),
        Some(1) => Some("normal"),
        Some(2) => Some("bypass"),
        _ => None,
    };
    let agent_name = live
        .try_get::<_, Option<String>>(1)?
        .or_else(|| row.agent_run_id.and(row.workflow_name.clone()));
    let reference = session_ref(&row);
    let locally_owned = row.machine_id == machine_id;
    let can_proxy_attach = can_proxy_attach(&row, row.terminal_context.as_ref());
    Ok(ObservedSession {
        project_id: row.project_id.to_string(),
        session_type: match row.session_type.as_str() {
            "web_chat" => ObservedSessionType::WebChat,
            "terminal" => ObservedSessionType::Terminal,
            _ => ObservedSessionType::Other,
        },
        external_id: (!row.external_id.is_empty()).then_some(row.external_id),
        locally_owned,
        metadata: ObserveMetadata {
            reference,
            status: row.status.unwrap_or_else(|| "unknown".into()),
            source: row.source,
            chat_mode: text(&["chat_mode"])
                .or_else(|| mode.map(str::to_owned))
                .or(row.chat_mode),
            model: text(&["model", "model_id", "modelId"]).or(row.model),
            reasoning_effort: text(&[
                "reasoning_effort",
                "_effective_reasoning_effort",
                "_requested_reasoning_effort",
            ])
            .or(row.reasoning_effort),
            git_branch: row.git_branch,
            agent_name,
            agent_run_id: row.agent_run_id.map(|id| id.to_string()),
            workflow_name: row.workflow_name,
            can_proxy_attach,
            usage_input_tokens: count(row.usage_input_tokens).unwrap_or_default(),
            usage_output_tokens: count(row.usage_output_tokens).unwrap_or_default(),
            usage_cache_creation_tokens: count(row.usage_cache_creation_tokens).unwrap_or_default(),
            usage_cache_read_tokens: count(row.usage_cache_read_tokens).unwrap_or_default(),
            context_window: count(row.context_window),
            context_used_tokens: count(row.context_used_tokens),
            context_usage_ratio: row.context_usage_ratio,
            context_usage_confidence: row.context_usage_confidence,
            context_usage_source: row.context_usage_source,
            last_prompt_input_tokens: count(row.last_prompt_input_tokens),
            last_prompt_uncached_input_tokens: count(row.last_prompt_uncached_input_tokens),
            last_prompt_cache_creation_tokens: count(row.last_prompt_cache_creation_tokens),
            last_prompt_cache_read_tokens: count(row.last_prompt_cache_read_tokens),
            last_completion_output_tokens: count(row.last_completion_output_tokens),
        },
    })
}

impl ObserveHost for NativeObserve {
    fn session<'a>(
        &'a self,
        caller: &'a Caller,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ObservedSession>, ObserveError>> {
        Box::pin(async move {
            let Ok(id) = Uuid::parse_str(id) else {
                return Ok(None);
            };
            self.pool
                .read_snapshot(async |tx| {
                    let Some(row) = session_by_id(tx, id, RowLock::None)
                        .await?
                        .filter(|row| permits(caller, row))
                    else {
                        return Ok::<_, ObserveFailure>(None);
                    };
                    Ok(Some(observed(tx, row, self.machine_id).await?))
                })
                .await
                .map_err(ObserveFailure::wire)
        })
    }

    fn bind<'a>(
        &'a self,
        caller: &'a Caller,
        connection: WsConnectionId,
        previous: Option<&'a ObservationBinding>,
        next: Option<&'a ObservationBinding>,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async move {
            let registration = self
                .broker
                .observation_registration(ConnectionId::new(connection.get()));
            let Some(registration) = registration else {
                return if next.is_some() {
                    Err(refused())
                } else {
                    Ok(())
                };
            };
            if let Some(binding) = next {
                let row = self
                    .scoped_row(caller, &binding.session_id)
                    .await?
                    .ok_or_else(refused)?;
                if row.id.to_string() != binding.session_id
                    || row.project_id.to_string() != binding.project_id
                    || row.session_type != "terminal"
                    || (!row.external_id.is_empty()).then_some(row.external_id.as_str())
                        != binding.external_id.as_deref()
                {
                    return Err(refused());
                }
            }
            if !self.broker.replace_server_subscriptions(
                &registration,
                &selectors(previous),
                selectors(next),
            ) && next.is_some()
            {
                return Err(refused());
            }
            Ok(())
        })
    }

    fn unbind_connection(&self, connection: WsConnectionId) {
        self.broker
            .clear_observation_subscriptions(ConnectionId::new(connection.get()));
    }

    fn resume_blocked<'a>(
        &'a self,
        caller: &'a Caller,
        source_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, ObserveError>> {
        Box::pin(async move {
            self.continuation_source(caller, source_id)
                .await
                .map(|(_, reason)| reason.map(str::to_owned))
        })
    }

    fn release_source<'a>(
        &'a self,
        caller: &'a Caller,
        source_id: &'a str,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async move {
            let (row, reason) = self.continuation_source(caller, source_id).await?;
            if row.session_type != "terminal" || row.machine_id != self.machine_id {
                return Err(refused());
            }
            {
                let mut released = self.released.lock().map_err(|_| unavailable())?;
                if released
                    .get(&row.id)
                    .is_some_and(|proof| &proof.caller == caller)
                {
                    released.remove(&row.id);
                }
            }
            if let Some(reason) = reason {
                return Err(resume_blocked(reason));
            }
            let fence = self.pool.capture_fence();
            if !fence.is_current_for(&self.pool) {
                return Err(unavailable());
            }
            let Some(terminal) = fence
                .clone()
                .scope(self.terminal.release(&row, &fence))
                .await?
            else {
                return Err(ObserveError {
                    code: "ERROR",
                    message: "Failed to release source session".into(),
                });
            };
            let proof =
                ReleasedTerminal::from_released_row(&row, caller.clone(), fence, terminal).await;
            self.released
                .lock()
                .map_err(|_| unavailable())?
                .insert(row.id, proof);
            Ok(())
        })
    }

    fn continue_session<'a>(
        &'a self,
        caller: &'a Caller,
        request: ContinueRequest<'a>,
    ) -> BoxFut<'a, Result<ContinuedSession, ObserveError>> {
        Box::pin(self.continue_scoped(caller, request))
    }

    fn prepare_cli_attachments<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
        content: &'a str,
        attachments: &'a [Value],
    ) -> BoxFut<'a, Result<String, ObserveError>> {
        Box::pin(async move {
            let target = self.cli_target(caller, session_id, None).await?;
            if attachments.is_empty() {
                return Ok(content.into());
            }
            let home = self.home.clone();
            let content = content.to_owned();
            let attachments = attachments.to_vec();
            let cancel = AttachmentCancellation(Arc::new(Cancel::default()));
            let worker_cancel = Arc::clone(&cancel.0);
            tokio::task::spawn_blocking(move || {
                prepare_cli_attachments(
                    &home,
                    target.id,
                    Uuid::new_v4(),
                    &content,
                    &attachments,
                    &worker_cancel,
                )
                .map_err(|error| match error {
                    CliAttachmentError::Invalid(message) => ObserveError {
                        code: "INVALID_INPUT",
                        message,
                    },
                    _ => unavailable(),
                })
            })
            .await
            .map_err(|_| unavailable())?
        })
    }

    fn send_cli<'a>(
        &'a self,
        caller: &'a Caller,
        mut message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>> {
        Box::pin(async move {
            let target = self
                .cli_target(caller, message.session_id, message.attached_origin)
                .await?;
            message.attached_origin = message.attached_origin.or(Some(message.session_id));
            self.terminal.deliver(caller, &target, message).await
        })
    }
}
