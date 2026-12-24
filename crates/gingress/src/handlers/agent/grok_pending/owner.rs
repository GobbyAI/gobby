//! Dormant handler binding for Grok pending context.

use std::collections::HashSet;

use gobby_agents::messaging::mailbox::pending_ids_in;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::mutate_in;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::paging::{
    BRIEFING_MAX_COMPONENTS, PreparedFlush, component_parts, enqueue_within_caps, page_origin,
    prepare_flush,
};
use super::state::{
    BRIEFING_VARIABLE, DELIVERY_VARIABLE, PendingState, QueueCodecError, TURN_CONTEXT_VARIABLE,
    read_queue,
};
use super::{PendingComponent, PendingQueue};
use crate::envelope::python_strip;
use crate::seams::{GrokPendingContext, PendingContextError};

const BRIEFING_TURN: &str = "_grok_briefing_turn";
const JUST_MATERIALIZED: &str = "_session_just_materialized";
const STAGED_EFFECTS: &str = "_gobby_staged_effects";
const PLAN_MODE: &str = "plan_mode";
const PLAN_DELIVERED: &str = "plan_skill_directive_delivered";
const MAILBOX_PREFIX: &str = "p2p:";

pub fn mailbox_component_id(message: &str) -> String {
    format!("{MAILBOX_PREFIX}{message}")
}

pub(crate) fn is_mailbox_component(id: &str) -> bool {
    id.starts_with(MAILBOX_PREFIX)
}
const RESPONSE_KEYS: &[&str] = &[
    BRIEFING_VARIABLE,
    TURN_CONTEXT_VARIABLE,
    DELIVERY_VARIABLE,
    PLAN_MODE,
    PLAN_DELIVERED,
];

/// Persists handler-side queue changes using the daemon's existing pool.
pub struct GrokPendingOwner<'a> {
    pool: &'a Pool,
}

impl<'a> GrokPendingOwner<'a> {
    pub fn new(pool: &'a Pool) -> Self {
        Self { pool }
    }

    /// Stash mailbox references in the existing briefing, without advancing delivery.
    pub async fn enqueue_mailbox(
        &self,
        session: Uuid,
        mut components: Vec<PendingComponent>,
        selection_limit: usize,
        open: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<Vec<PendingComponent>, PendingContextError> {
        self.pool
            .transaction(None, async |tx| {
                if !open() {
                    return Ok(Ok(Vec::new()));
                }
                let (stale, pending) =
                    match check_mailbox_components(tx, session, &components).await {
                        Ok(state) => state,
                        Err(error) => return Ok(Err(error)),
                    };
                components.retain(|component| {
                    mailbox_id(component).is_some_and(|id| pending.contains(&id))
                });
                mutate_in(tx, session, RESPONSE_KEYS, false, |variables| {
                    let queued = || {
                        if !open() {
                            return Ok((Vec::new(), false));
                        }
                        let mut state =
                            PendingState::from_variables(variables).map_err(codec_error)?;
                        let pruned = state.briefing.acknowledge(&stale);
                        let before = state.briefing.pending().len();
                        let mut queued_mail = state
                            .briefing
                            .pending()
                            .iter()
                            .chain(
                                state
                                    .delivery
                                    .iter()
                                    .flat_map(|delivery| delivery.components.pending()),
                            )
                            .filter(|component| is_mailbox_component(&component.id))
                            .count();
                        for component in &components {
                            if queued_mail >= selection_limit
                                || state.briefing.pending().len() >= BRIEFING_MAX_COMPONENTS
                            {
                                break;
                            }
                            let already_queued = state
                                .briefing
                                .pending()
                                .iter()
                                .chain(
                                    state
                                        .delivery
                                        .iter()
                                        .flat_map(|delivery| delivery.components.pending()),
                                )
                                .any(|item| {
                                    item.id == component.id
                                        || item
                                            .message_ids
                                            .iter()
                                            .any(|id| component.message_ids.contains(id))
                                });
                            if !already_queued {
                                state.briefing.enqueue(component.clone());
                                queued_mail += 1;
                            }
                        }
                        let changed = pruned || state.briefing.pending().len() != before;
                        if changed {
                            state.write_variables(variables).map_err(codec_error)?;
                        }
                        let selected = if state.delivery.is_some() {
                            Vec::new()
                        } else {
                            components
                                .into_iter()
                                .filter_map(|component| {
                                    state
                                        .briefing
                                        .pending()
                                        .iter()
                                        .find(|item| item.id == component.id)
                                        .cloned()
                                })
                                .collect()
                        };
                        Ok((selected, changed))
                    };
                    match queued() {
                        Ok((selected, changed)) => (Ok(selected), changed),
                        Err(error) => (Err(error), false),
                    }
                })
                .await
            })
            .await
            .map_err(|_| storage_error("mailbox briefing transaction failed"))?
    }

    async fn respond(
        &self,
        event: &HookEvent,
        response: &mut HookResponse,
        stash: bool,
    ) -> Result<(), PendingContextError> {
        let Some(session) = bound_grok(event)? else {
            return Ok(());
        };
        let mut next_response = response.clone();
        self.pool
            .transaction(None, async |tx| {
                let stale = match check_mailbox_components(tx, session, &[]).await {
                    Ok((stale, _)) => stale,
                    Err(error) => return Ok(Err(error)),
                };
                mutate_in(
                    tx,
                    session,
                    RESPONSE_KEYS,
                    false,
                    |variables| match prepare_response(
                        variables,
                        event,
                        &mut next_response,
                        session,
                        stash,
                        &stale,
                    ) {
                        Ok(changed) => (Ok(()), changed),
                        Err(error) => (Err(error), false),
                    },
                )
                .await
            })
            .await
            .map_err(|_| storage_error("pending context transaction failed"))??;
        *response = next_response;
        Ok(())
    }
}

impl GrokPendingContext for GrokPendingOwner<'_> {
    fn mark_briefing_turn<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async move {
            if event.event_type != HookEventType::BeforeAgent {
                return Ok(());
            }
            let Some(session) = bound_grok(event)? else {
                return Ok(());
            };
            let rows = self
                .pool
                .read_snapshot(async |tx| {
                    session_rows(tx, SessionSelector::SessionIds(&[session]), RowLock::None).await
                })
                .await
                .map_err(|_| storage_error("session activity lookup failed"))?;
            if rows.first().is_some_and(|row| {
                row.message_count.unwrap_or_default() <= 0
                    && row.turn_count.unwrap_or_default() <= 0
            }) {
                event
                    .metadata
                    .insert(BRIEFING_TURN.into(), Value::Bool(true));
            }
            Ok(())
        })
    }

    fn process_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async move {
            let result = self.respond(event, response, true).await;
            if event.source == SessionSource::Grok {
                event.metadata.remove(BRIEFING_TURN);
                event.metadata.remove(JUST_MATERIALIZED);
            }
            result
        })
    }

    fn flush_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(self.respond(event, response, false))
    }
}

fn storage_error(message: &str) -> PendingContextError {
    PendingContextError::Storage {
        message: message.into(),
    }
}

fn codec_error(_: QueueCodecError) -> PendingContextError {
    storage_error("invalid pending context state")
}

fn mailbox_id(component: &PendingComponent) -> Option<Uuid> {
    Uuid::parse_str(component.id.strip_prefix(MAILBOX_PREFIX)?).ok()
}

async fn check_mailbox_components(
    tx: &Transaction<'_>,
    session: Uuid,
    incoming: &[PendingComponent],
) -> Result<(Vec<String>, HashSet<Uuid>), PendingContextError> {
    // Both reads and the update share the session variables advisory lock.
    let briefing = mutate_in(tx, session, &[BRIEFING_VARIABLE], false, |variables| {
        (read_queue(variables.get(BRIEFING_VARIABLE)), false)
    })
    .await
    .map_err(|_| storage_error("mailbox briefing read failed"))?
    .map_err(codec_error)?;
    let mailbox = briefing
        .pending()
        .iter()
        .filter(|component| is_mailbox_component(&component.id))
        .map(|component| (&component.id, mailbox_id(component)))
        .collect::<Vec<_>>();
    let ids = mailbox
        .iter()
        .filter_map(|(_, id)| *id)
        .chain(incoming.iter().filter_map(mailbox_id))
        .collect::<Vec<_>>();
    let pending = pending_ids_in(tx, session, &ids)
        .await
        .map_err(|_| storage_error("mailbox pending ID read failed"))?
        .into_iter()
        .collect::<HashSet<_>>();
    let stale = mailbox
        .into_iter()
        .filter(|(_, id)| id.is_none_or(|id| !pending.contains(&id)))
        .map(|(component, _)| component.clone())
        .collect();
    Ok((stale, pending))
}

fn bound_grok(event: &HookEvent) -> Result<Option<Uuid>, PendingContextError> {
    if event.source != SessionSource::Grok {
        return Ok(None);
    }
    // Ingress binds this metadata after resolving the admitted machine's session.
    event
        .metadata
        .get("_platform_session_id")
        .and_then(Value::as_str)
        .map(|id| Uuid::parse_str(id).map_err(|_| PendingContextError::QueueUnavailable))
        .transpose()
}

fn prepare_response(
    variables: &mut Map<String, Value>,
    event: &HookEvent,
    response: &mut HookResponse,
    session: Uuid,
    stash: bool,
    stale_mailbox: &[String],
) -> Result<bool, PendingContextError> {
    let mut state = PendingState::from_variables(variables).map_err(codec_error)?;
    let mut changed = state.briefing.acknowledge(stale_mailbox);
    changed |= stash && stash_response(&mut state, event, response, session);
    if state.delivery.is_none() {
        let needs_plan = variables.get(PLAN_MODE).and_then(Value::as_bool) == Some(true)
            && variables.get(PLAN_DELIVERED).and_then(Value::as_bool) != Some(true);
        changed |= filter_plan_directives(&mut state.briefing, needs_plan);
    }
    let denied = matches!(response.decision, HookDecision::Block | HookDecision::Deny);
    let before_tool = event.event_type == HookEventType::BeforeTool;
    let stop = matches!(
        event.event_type,
        HookEventType::Stop | HookEventType::SubagentStop
    );
    if before_tool {
        response.context = None;
        response.context_parts.clear();
    }
    if stop && !denied && state.briefing.pending().is_empty() && state.delivery.is_none() {
        changed |= !state.turn_context.pending().is_empty();
        state.finish_allowing_stop();
    }
    let can_deliver =
        (before_tool && !denied && response.permission_decision != Some(PermissionDecision::Deny))
            || (stop && (denied || !state.briefing.pending().is_empty()));
    if can_deliver && delivery_id(event).is_some() {
        let prepared = prepare_flush(&state).map_err(|_| PendingContextError::QueueUnavailable)?;
        if let Some(mut prepared) = prepared {
            // Mailbox receipts require a live reservation and full wire visibility.
            prepared
                .represented
                .retain(|component| !is_mailbox_component(&component.id));
            if !prepared.represented.is_empty() {
                apply_prepared(response, prepared, session)?;
                changed = true;
            }
        }
    }
    if changed {
        state.write_variables(variables).map_err(codec_error)?;
    }
    Ok(changed)
}

fn filter_plan_directives(briefing: &mut PendingQueue, needs_plan: bool) -> bool {
    let mut keep_origin = None;
    let mut kept_contributor = false;
    let mut changed = false;
    briefing.components.retain_mut(|component| {
        let Some(directive) = component
            .plan_directive
            .as_deref()
            .filter(|text| !text.is_empty())
        else {
            return true;
        };
        let origin = page_origin(&component.id).unwrap_or(&component.id);
        if needs_plan && keep_origin.is_none() {
            keep_origin = Some(origin.to_owned());
        }
        let keep = keep_origin.as_deref() == Some(origin);
        let previous_parts = component.parts.len();
        component.parts.retain(|(label, text)| {
            if !PendingComponent::is_plan_contributor(label, text, directive) {
                return true;
            }
            if keep && !kept_contributor {
                kept_contributor = true;
                return true;
            }
            false
        });
        if previous_parts != component.parts.len() {
            component.text = component
                .parts
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            changed = true;
        }
        if keep {
            return true;
        }
        component.plan_directive = None;
        if let Some(updates) = component
            .staged_effects
            .get_mut("session_variables")
            .and_then(Value::as_object_mut)
        {
            updates.remove(PLAN_DELIVERED);
            if updates.is_empty() {
                component.staged_effects.remove("session_variables");
            }
        }
        changed = true;
        !component.text.is_empty()
            || !component.message_ids.is_empty()
            || component
                .staged_effects
                .keys()
                .any(|key| key != "session_id")
    });
    changed
}

fn delivery_id(event: &HookEvent) -> Option<&str> {
    event
        .data
        .get("source_event_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn stash_response(
    state: &mut PendingState,
    event: &HookEvent,
    response: &mut HookResponse,
    session: Uuid,
) -> bool {
    let mut parts = response.context_contributors();
    if let Some(message) = &response.system_message {
        parts.push(("system_message".into(), message.clone()));
    }
    for (_, text) in &mut parts {
        *text = python_strip(text).into();
    }
    parts.retain(|(_, text)| !text.is_empty());
    if parts.is_empty() {
        return false;
    }
    let text = parts
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let staged_effects = response
        .metadata
        .remove(STAGED_EFFECTS)
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let envelope = delivery_id(event).unwrap_or("direct");
    let (queue, id, briefing) = if event.metadata.get(JUST_MATERIALIZED) == Some(&Value::Bool(true))
    {
        (&mut state.briefing, format!("startup:{session}"), true)
    } else if event.event_type == HookEventType::SessionStart {
        (
            &mut state.briefing,
            format!("session_start:{envelope}"),
            true,
        )
    } else if event.metadata.get(BRIEFING_TURN) == Some(&Value::Bool(true))
        || !staged_effects.is_empty()
    {
        (&mut state.briefing, format!("turn:{envelope}"), true)
    } else {
        let id = next_turn_id(&state.turn_context, envelope);
        (&mut state.turn_context, id, false)
    };
    let plan_directive = stashed_plan_directive(&staged_effects, &parts);
    let component = PendingComponent {
        id,
        text,
        message_ids: Vec::new(),
        parts,
        staged_effects,
        plan_directive,
    };
    response.context = None;
    response.context_parts.clear();
    response.system_message = None;
    enqueue_within_caps(queue, component, briefing)
}

/// grok_pending_context.py:412-413: a stash whose staged updates mark the plan directive
/// delivered records that directive. Python names the plan reference (:206-207); the directive
/// here is the first `skill:` part the rule's load effect contributed, so no code names it.
fn stashed_plan_directive(
    staged: &Map<String, Value>,
    parts: &[(String, String)],
) -> Option<String> {
    staged
        .get("session_variables")
        .and_then(|updates| updates.get(PLAN_DELIVERED))
        .and_then(Value::as_bool)
        .filter(|delivered| *delivered)?;
    parts
        .iter()
        .find(|(label, _)| label.starts_with("skill:"))
        .map(|(_, text)| text.clone())
}

fn next_turn_id(queue: &PendingQueue, envelope: &str) -> String {
    let prefix = format!("ctx:{envelope}:");
    let last = queue
        .pending()
        .iter()
        .filter_map(|component| {
            let original = super::paging::page_origin(&component.id).unwrap_or(&component.id);
            original.strip_prefix(&prefix)?.parse::<u64>().ok()
        })
        .max()
        .unwrap_or_default();
    format!("{prefix}{}", last.saturating_add(1))
}

fn apply_prepared(
    response: &mut HookResponse,
    prepared: PreparedFlush,
    session: Uuid,
) -> Result<(), PendingContextError> {
    // grok_pending_context.py:737-738: the represented components' labelled parts replace the
    // context; the adapter's renderer pages them.
    response.context = None;
    response.context_parts.clear();
    response.add_context(component_parts(&prepared.represented), false);
    if prepared.represented.is_empty() {
        return Ok(());
    }
    let decode = |raw: Value| {
        serde_json::from_value::<StagedEffects>(raw)
            .map_err(|_| storage_error("invalid pending context receipt effects"))
    };
    let mut effects = match response.metadata.remove(STAGED_EFFECTS) {
        Some(raw) => decode(raw)?,
        None => StagedEffects::default(),
    };
    let mut ids = Vec::new();
    for component in prepared.represented {
        ids.push(component.id);
        effects = effects.merge(&decode(Value::Object(component.staged_effects))?);
        if !component.message_ids.is_empty() {
            effects = effects.merge(&StagedEffects {
                pending_message_ids: Some(json!(component.message_ids)),
                pending_message_session_id: Some(json!(session)),
                ..StagedEffects::default()
            });
        }
    }
    effects.grok_context_ids = Some(json!(ids));
    effects.session_id = Some(json!(session));
    let effects = serde_json::to_value(effects)
        .map_err(|_| storage_error("could not encode pending context receipt"))?;
    response.metadata.insert(STAGED_EFFECTS.into(), effects);
    Ok(())
}

#[cfg(test)]
mod tests;
