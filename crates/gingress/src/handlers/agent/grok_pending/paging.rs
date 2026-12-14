//! Stable storage identities for losslessly staged context pieces.

use std::collections::HashSet;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::adapters::degradation::{ContextError, ContextPiece};

use super::{PendingComponent, PendingQueue, state::PendingState};

const BRIEFING_MAX_COMPONENTS: usize = 64;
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

/// Split an original component once. Persist rendered text and label together,
/// leaving receipt metadata exclusively on its final piece.
pub fn stage_component(
    component: &PendingComponent,
    limit: usize,
    mut split: impl FnMut(&str, &str, usize) -> Result<Vec<ContextPiece>, ContextError>,
) -> Result<Vec<PendingComponent>, ContextError> {
    if page_origin(&component.id).is_some() {
        return Ok(vec![component.clone()]);
    }
    let mut pieces = Vec::new();
    for (part, body) in stored_parts(component) {
        let pages = split(part, body, limit)?;
        if pages.is_empty() {
            return Err(ContextError::Unpageable("pending context".to_owned()));
        }
        let is_plan_contributor = component
            .plan_directive
            .as_deref()
            .is_some_and(|directive| PendingComponent::is_plan_contributor(part, body, directive));
        if is_plan_contributor && pages.len() != 1 {
            return Err(ContextError::Unpageable("plan directive".to_owned()));
        }
        pieces.extend(pages.into_iter().map(|piece| (piece, is_plan_contributor)));
    }
    let total = pieces.len();
    Ok(pieces
        .into_iter()
        .enumerate()
        .map(|(index, (piece, is_plan_contributor))| {
            let number = index + 1;
            let id = if total == 1 {
                component.id.clone()
            } else {
                format!(
                    "page:{}:{}:{number}:{total}",
                    component.id.len(),
                    component.id
                )
            };
            let text = piece.text().into_owned();
            let label = piece.label().into_owned();
            PendingComponent {
                id,
                parts: vec![(label, text.clone())],
                text,
                message_ids: if number == total {
                    component.message_ids.clone()
                } else {
                    Vec::new()
                },
                staged_effects: if number == total {
                    component.staged_effects.clone()
                } else {
                    Default::default()
                },
                // The final page keeps the marker so its flag can be rechecked
                // even after the directive page has been acknowledged.
                plan_directive: if is_plan_contributor || number == total {
                    component.plan_directive.clone()
                } else {
                    None
                },
            }
        })
        .collect())
}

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

fn budget_size(component: &PendingComponent) -> Result<usize, ContextError> {
    serde_json::to_vec(&BudgetView {
        id: &component.id,
        text: &component.text,
        message_ids: &component.message_ids,
        staged_effects: &component.staged_effects,
        plan_directive: component.plan_directive.as_deref(),
    })
    .map(|bytes| bytes.len())
    .map_err(|_| ContextError::Effect("invalid pending context budget".to_owned()))
}

fn flattened(component: &PendingComponent) -> (String, ContextPiece) {
    let label = match component.parts.as_slice() {
        [(label, text)] if text == &component.text => label,
        _ => &component.id,
    };
    (
        component.id.clone(),
        ContextPiece {
            part: label.clone(),
            body: component.text.clone(),
            number: 0,
            total: 0,
        },
    )
}

/// Queue-authorized ordered prefix and count of pieces withheld from the renderer.
pub struct SelectedPrefix {
    pub pieces: Vec<(String, ContextPiece)>,
    pub queued_after: usize,
}

/// Apply storage thresholds to already staged pieces without consuming them.
/// The renderer applies the provider text limit and may ship a shorter prefix.
pub fn select_prefix(
    briefing: &PendingQueue,
    turn: &PendingQueue,
) -> Result<SelectedPrefix, ContextError> {
    let briefing = briefing.pending();
    let turn = turn.pending();
    let mut pieces: Vec<_> = briefing
        .iter()
        .take(BRIEFING_MAX_COMPONENTS)
        .map(flattened)
        .collect();
    if briefing.len() <= BRIEFING_MAX_COMPONENTS {
        let mut bytes = 2_usize; // JSON array brackets
        for (index, component) in turn.iter().take(TURN_MAX_COMPONENTS).enumerate() {
            let size = budget_size(component)?;
            let candidate = bytes
                .saturating_add(size)
                .saturating_add(usize::from(index > 0));
            if size > TURN_MAX_COMPONENT_BYTES || candidate > TURN_MAX_TOTAL_BYTES {
                break;
            }
            bytes = candidate;
            pieces.push(flattened(component));
        }
    }
    let queued_after = briefing.len() + turn.len() - pieces.len();
    Ok(SelectedPrefix {
        pieces,
        queued_after,
    })
}

/// Rendered context and the exact represented components for a later receipt.
pub struct PreparedFlush {
    pub text: String,
    pub represented: Vec<PendingComponent>,
}

fn stage_queue(
    queue: &PendingQueue,
    limit: usize,
    split: &mut impl FnMut(&str, &str, usize) -> Result<Vec<ContextPiece>, ContextError>,
) -> Result<PendingQueue, ContextError> {
    let mut components = Vec::new();
    for component in queue.pending() {
        components.extend(stage_component(component, limit, &mut *split)?);
    }
    Ok(PendingQueue { components })
}

/// Stage and select without acknowledging. Keep promised turn overflow durable,
/// including the preceding unacknowledged turn prefix, in original queue order.
pub fn prepare_flush(
    state: &mut PendingState,
    limit: usize,
    mut split: impl FnMut(&str, &str, usize) -> Result<Vec<ContextPiece>, ContextError>,
    render: impl FnOnce(
        &[(String, ContextPiece)],
        usize,
        usize,
    ) -> Result<(String, Vec<String>), ContextError>,
) -> Result<Option<PreparedFlush>, ContextError> {
    if state.delivery.is_some()
        || (state.briefing.pending().is_empty() && state.turn_context.pending().is_empty())
    {
        return Ok(None);
    }
    let mut briefing = stage_queue(&state.briefing, limit, &mut split)?;
    let mut turn = stage_queue(&state.turn_context, limit, &mut split)?;
    let components = briefing.pending().iter().chain(turn.pending());
    let mut ids = HashSet::new();
    if !components
        .clone()
        .all(|component| ids.insert(component.id.as_str()))
    {
        return Err(ContextError::Effect(
            "duplicate pending context identity".to_owned(),
        ));
    }
    let selected = select_prefix(&briefing, &turn)?;
    let (text, shipped_ids) = render(&selected.pieces, selected.queued_after, limit)?;
    if shipped_ids.len() > selected.pieces.len()
        || !shipped_ids
            .iter()
            .zip(&selected.pieces)
            .all(|(shipped, (eligible, _))| shipped == eligible)
    {
        return Err(ContextError::Effect(
            "invalid represented context prefix".to_owned(),
        ));
    }
    let represented = components.take(shipped_ids.len()).cloned().collect();
    if shipped_ids.len() < briefing.pending().len() + turn.pending().len() {
        briefing.components.append(&mut turn.components);
    }
    state.briefing = briefing;
    state.turn_context = turn;
    Ok(Some(PreparedFlush { text, represented }))
}
