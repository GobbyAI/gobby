use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::{
    compact_continuation::SameTerminal,
    hook_rows::{HookContextUsage, HookMutationScope},
};
use gobby_workflows::event::{HookEvent, HookResponse, SessionSource};
use serde_json::Value;
use uuid::Uuid;

/// Authenticated scope and owners for one admitted delivery.
#[derive(Clone, Copy)]
pub struct CompactionPorts<'a> {
    pub bound: Option<&'a BoundSession>,
    pub scope: HookMutationScope,
    pub shutting_down: bool,
    pub now: DateTime<Utc>,
    pub attention: Option<&'a dyn CompactionAttention>,
    pub sessions: Option<&'a dyn CompactionSessions>,
    pub terminal: Option<&'a dyn CompactionTerminal>,
    pub summaries: Option<&'a dyn CompactionSummaries>,
}

#[derive(Clone, Copy)]
pub struct CompactionTarget {
    pub id: Uuid,
    pub scope: HookMutationScope,
}

/// The session owner's persisted values for a scoped PostCompact lookup.
#[derive(Clone)]
pub struct CompactionSession {
    pub id: Uuid,
    pub machine_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub source: String,
    pub external_id: String,
    pub model: Option<String>,
    pub context_window: Option<i32>,
    pub terminal_context: Option<Value>,
}

pub type CompactionEffect<'a, T = ()> = BoxFut<'a, Result<T, HandlerError>>;

pub trait CompactionAttention: Sync {
    /// Publish the PreCompact attention state for the verified session.
    fn publish<'a>(
        &'a self,
        target: CompactionTarget,
        bound: &'a BoundSession,
    ) -> CompactionEffect<'a>;
}

/// Each operation uses the supplied machine and project when accessing the row.
pub trait CompactionSessions: Sync {
    fn load(&self, target: CompactionTarget) -> CompactionEffect<'_, Option<CompactionSession>>;
    fn set_awaiting_handoff(&self, target: CompactionTarget) -> CompactionEffect<'_, bool>;
    fn set_awaiting_handoff_with_proof<'a>(
        &'a self,
        target: CompactionTarget,
        _proof: Option<&'a dyn SameTerminal>,
    ) -> CompactionEffect<'a, bool> {
        self.set_awaiting_handoff(target)
    }
    fn reset_context_usage<'a>(
        &'a self,
        target: CompactionTarget,
        usage: HookContextUsage<'a>,
    ) -> CompactionEffect<'a, bool>;
    /// Prepare the in-place epoch and consume its provider compact marker.
    fn prepare_context_loss(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    /// Record when the provider reported its compaction. The pipeline stamps a Claude one from
    /// its verified transcript parent.
    fn stamp_compact_notification(
        &self,
        target: CompactionTarget,
        at: DateTime<Utc>,
    ) -> CompactionEffect<'_>;
    fn reset_agent_context(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn clear_queued_context(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn restore_task_context(&self, target: CompactionTarget) -> CompactionEffect<'_>;
}

/// Operations delegate to the terminal owner for the authenticated target.
pub trait CompactionTerminal: Sync {
    /// Records the submit of a compaction the provider raised `at`.
    fn record_submit(&self, target: CompactionTarget, at: DateTime<Utc>) -> CompactionEffect<'_>;
    fn watch_codex_compact(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn notify_compact_boundary<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a>;
    fn continue_handoff<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a>;
}

pub trait CompactionSummaries: Sync {
    fn schedule<'a>(
        &'a self,
        target: CompactionTarget,
        event: &'a HookEvent,
    ) -> CompactionEffect<'a>;
}

pub async fn pre_compact(
    event: &mut HookEvent,
    ports: &CompactionPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    pre_compact_with_proof(event, ports, None).await
}

pub async fn pre_compact_with_proof(
    event: &mut HookEvent,
    ports: &CompactionPorts<'_>,
    proof: Option<&dyn SameTerminal>,
) -> Result<HookResponse, HandlerError> {
    let Some((target, bound)) = bound_target(ports) else {
        return Ok(HookResponse::default());
    };
    if let Some(attention) = ports.attention {
        attention.publish(target, bound).await?;
    }

    let trigger = event.data.get("trigger").and_then(Value::as_str);
    if matches!(trigger, Some("manual" | "user" | "compact")) {
        if let Some(terminal) = ports.terminal {
            terminal
                .record_submit(target, super::event_time(event))
                .await?;
        }
        if let Some(sessions) = ports.sessions {
            if !ports.shutting_down {
                sessions
                    .set_awaiting_handoff_with_proof(target, proof)
                    .await?;
            }
            if event.source == SessionSource::Codex
                && let Some(terminal) = ports.terminal
                && terminal.watch_codex_compact(target).await.is_err()
            {
                tracing::warn!("PreCompact could not watch the Codex compact boundary");
            }
        }
    }

    if let Some(summaries) = ports.summaries
        && summaries.schedule(target, event).await.is_err()
    {
        tracing::warn!("PreCompact could not schedule a session summary");
    }
    Ok(HookResponse::default())
}

pub async fn post_compact(
    event: &mut HookEvent,
    ports: &CompactionPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    let response = HookResponse::default();
    let (Some((target, _)), Some(sessions)) = (bound_target(ports), ports.sessions) else {
        return Ok(response);
    };
    let session = match sessions.load(target).await {
        Ok(Some(session)) => session,
        Ok(None) => return Ok(response),
        Err(_) => {
            tracing::warn!("PostCompact could not load the session");
            return Ok(response);
        }
    };
    if session.id != target.id
        || session.machine_id != Some(target.scope.machine_id)
        || session.project_id != Some(target.scope.project_id)
        || session.external_id != event.session_id
        || session.source != event.source.as_str()
        || !matches!(
            event.source,
            SessionSource::Claude
                | SessionSource::Codex
                | SessionSource::Droid
                | SessionSource::Agy
                | SessionSource::Grok
        )
    {
        return Ok(response);
    }

    if let Some(terminal) = ports.terminal
        && terminal
            .notify_compact_boundary(target, &session)
            .await
            .is_err()
    {
        tracing::warn!("PostCompact could not notify the terminal boundary");
    }
    if event.source != SessionSource::Claude
        && sessions
            .stamp_compact_notification(target, ports.now)
            .await
            .is_err()
    {
        tracing::warn!("PostCompact could not stamp the compact notification");
    }

    let usage = HookContextUsage {
        source: &session.source,
        confidence: "unknown",
        timestamp: ports.now,
        model: session.model.as_deref(),
        context_window: session.context_window,
        context_used_tokens: None,
        context_usage_ratio: None,
        raw_prompt_footprint: None,
        uncached_prompt_tokens: None,
        cache_read_tokens: None,
        cache_creation_tokens: None,
        output_tokens: None,
    };
    if !matches!(sessions.reset_context_usage(target, usage).await, Ok(true)) {
        tracing::warn!("PostCompact could not reset context usage");
    }

    if event.source == SessionSource::Grok {
        if apply_context_loss(sessions, target).await.is_err() {
            tracing::warn!("PostCompact could not refresh the compacted session context");
        }
        if let Some(terminal) = ports.terminal
            && terminal.continue_handoff(target, &session).await.is_err()
        {
            tracing::warn!("PostCompact could not continue the handoff");
        }
    }
    Ok(response)
}

fn bound_target<'a>(ports: &CompactionPorts<'a>) -> Option<(CompactionTarget, &'a BoundSession)> {
    let bound = ports.bound?;
    let row = bound.row();
    let machine = Uuid::parse_str(row.machine_id.as_deref()?).ok()?;
    if machine != ports.scope.machine_id {
        return None;
    }
    let id = Uuid::parse_str(&row.id).ok()?;
    Some((
        CompactionTarget {
            id,
            scope: ports.scope,
        },
        bound,
    ))
}

async fn apply_context_loss(
    sessions: &dyn CompactionSessions,
    target: CompactionTarget,
) -> Result<(), HandlerError> {
    sessions.prepare_context_loss(target).await?;
    sessions.reset_agent_context(target).await?;
    sessions.clear_queued_context(target).await?;
    sessions.restore_task_context(target).await
}

#[cfg(test)]
#[path = "compaction/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "compaction/manual_continuation_tests.rs"]
mod manual_continuation_tests;
