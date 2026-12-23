//! Stable storage identities and caps for queued context, and the flush that ships it.

use std::collections::HashSet;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::adapters::degradation::ContextError;

use super::{PendingComponent, PendingQueue, state::PendingState};

pub(super) const BRIEFING_MAX_COMPONENTS: usize = 64;
const TURN_MAX_COMPONENTS: usize = 32;
const TURN_MAX_COMPONENT_BYTES: usize = 8_192;
const TURN_MAX_TOTAL_BYTES: usize = 16_384;

pub(super) fn page_origin(id: &str) -> Option<&str> {
    let (length, tail) = id.strip_prefix("page:")?.split_once(':')?;
    let length = length.parse::<usize>().ok()?;
    let (origin, suffix) = tail.split_at_checked(length)?;
    let (number, total) = suffix.strip_prefix(':')?.split_once(':')?;
    let number = number.parse::<usize>().ok()?;
    let total = total.parse::<usize>().ok()?;
    (total > 1 && (1..=total).contains(&number)).then_some(origin)
}

fn stored_parts(component: &PendingComponent) -> Vec<(&str, &str)> {
    if !component.parts.is_empty()
        && component.parts.iter().all(|(_, body)| !body.is_empty())
        && component
            .parts
            .iter()
            .map(|(_, body)| body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
            == component.text
    {
        component
            .parts
            .iter()
            .map(|(label, body)| (label.as_str(), body.as_str()))
            .collect()
    } else {
        vec![(&component.id, &component.text)]
    }
}

/// `_component_parts` (grok_pending_context.py:193-198): each component with text contributes
/// its stored labelled parts, or its id and text.
pub fn component_parts(components: &[PendingComponent]) -> Vec<(String, String)> {
    components
        .iter()
        .filter(|component| !component.text.is_empty())
        .flat_map(stored_parts)
        .map(|(label, body)| (label.to_owned(), body.to_owned()))
        .collect()
}

/// `_budget_view` (grok_pending_context.py:169-171): the stored component without `parts`,
/// which repeat its text.
#[derive(Serialize)]
struct BudgetView<'a> {
    id: &'a str,
    text: &'a str,
    message_ids: &'a [String],
    #[serde(skip_serializing_if = "Map::is_empty")]
    staged_effects: &'a Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_directive: Option<&'a str>,
}

fn budget_view(component: &PendingComponent) -> BudgetView<'_> {
    BudgetView {
        id: &component.id,
        text: &component.text,
        message_ids: &component.message_ids,
        staged_effects: &component.staged_effects,
        plan_directive: component.plan_directive.as_deref(),
    }
}

/// `_serialized_size` (grok_pending_context.py:165-166). A view that cannot be encoded counts
/// as over every budget.
fn serialized_size(value: &impl Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Queue a stashed component under Python's caps (grok_pending_context.py:414-445). A full
/// briefing refuses the new component. A turn component over its byte budget is refused, and
/// the oldest turn components go until the count and the total size fit. Returns whether the
/// queue changed.
pub(super) fn enqueue_within_caps(
    queue: &mut PendingQueue,
    component: PendingComponent,
    briefing: bool,
) -> bool {
    let before = queue.components.len();
    if briefing {
        if before >= BRIEFING_MAX_COMPONENTS {
            tracing::error!(id = %component.id, "Dropping Grok briefing component after defensive cap");
            return false;
        }
        queue.enqueue(component);
        return queue.components.len() != before;
    }
    if serialized_size(&budget_view(&component)) > TURN_MAX_COMPONENT_BYTES {
        tracing::debug!(id = %component.id, "Dropping oversized Grok turn-context component");
        return false;
    }
    queue.enqueue(component);
    if queue.components.len() == before {
        return false;
    }
    while queue.components.len() > TURN_MAX_COMPONENTS
        || serialized_size(&queue.components.iter().map(budget_view).collect::<Vec<_>>())
            > TURN_MAX_TOTAL_BYTES
    {
        let dropped = queue.components.remove(0);
        tracing::debug!(id = %dropped.id, "Dropping oldest Grok turn-context component");
    }
    true
}

/// The queued components one flush represents, for a later receipt.
pub struct PreparedFlush {
    pub represented: Vec<PendingComponent>,
}

/// The flush of `_flush_plan` (grok_pending_context.py:579-678): every queued briefing and
/// turn component ships whole, with no budget at flush. The adapter's renderer pages the
/// parts and carries what does not fit.
pub fn prepare_flush(state: &PendingState) -> Result<Option<PreparedFlush>, ContextError> {
    if state.delivery.is_some() {
        return Ok(None);
    }
    let represented: Vec<_> = state
        .briefing
        .pending()
        .iter()
        .chain(state.turn_context.pending())
        .cloned()
        .collect();
    if represented.is_empty() {
        return Ok(None);
    }
    let mut ids = HashSet::new();
    if !represented
        .iter()
        .all(|component| ids.insert(component.id.as_str()))
    {
        return Err(ContextError::Effect(
            "duplicate pending context identity".to_owned(),
        ));
    }
    Ok(Some(PreparedFlush { represented }))
}
