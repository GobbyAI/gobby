//! Python-compatible queue variables and per-delivery phase state.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{PendingComponent, PendingQueue};

pub const BRIEFING_VARIABLE: &str = "grok_pending_briefing";
pub const TURN_CONTEXT_VARIABLE: &str = "grok_pending_turn_context";
pub const DELIVERY_VARIABLE: &str = "grok_pending_delivery";
pub const GROK_PENDING_KEYS: &[&str] =
    &[BRIEFING_VARIABLE, TURN_CONTEXT_VARIABLE, DELIVERY_VARIABLE];

/// Invalid durable state. Diagnostics deliberately exclude stored content.
#[derive(Debug, Eq, PartialEq)]
pub struct QueueCodecError;

impl fmt::Display for QueueCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid pending context state")
    }
}

impl std::error::Error for QueueCodecError {}

#[derive(Debug, Deserialize, Serialize)]
pub struct PendingDelivery {
    pub envelope_id: String,
    pub components: PendingQueue,
}

#[derive(Debug, Default)]
pub struct PendingState {
    pub briefing: PendingQueue,
    pub turn_context: PendingQueue,
    pub delivery: Option<PendingDelivery>,
}

pub(super) fn read_queue(value: Option<&Value>) -> Result<PendingQueue, QueueCodecError> {
    match value {
        None | Some(Value::Null) => Ok(PendingQueue::default()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| QueueCodecError),
    }
}

pub(super) fn read_delivery(
    value: Option<&Value>,
) -> Result<Option<PendingDelivery>, QueueCodecError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let delivery: PendingDelivery =
                serde_json::from_value(value.clone()).map_err(|_| QueueCodecError)?;
            if delivery.envelope_id.is_empty() || delivery.components.pending().is_empty() {
                return Err(QueueCodecError);
            }
            Ok(Some(delivery))
        }
    }
}

impl PendingState {
    /// Decode the entire scoped state before changing it, so corrupt state is
    /// reported as a typed failure rather than silently replaced with nothing.
    pub fn from_variables(variables: &Map<String, Value>) -> Result<Self, QueueCodecError> {
        Ok(Self {
            briefing: read_queue(variables.get(BRIEFING_VARIABLE))?,
            turn_context: read_queue(variables.get(TURN_CONTEXT_VARIABLE))?,
            delivery: read_delivery(variables.get(DELIVERY_VARIABLE))?,
        })
    }

    /// Encode the same three Python-readable variables without touching any
    /// other key or partially writing the state on an encoding failure.
    pub fn write_variables(
        &self,
        variables: &mut Map<String, Value>,
    ) -> Result<(), QueueCodecError> {
        let briefing = serde_json::to_value(&self.briefing).map_err(|_| QueueCodecError)?;
        let turn_context = serde_json::to_value(&self.turn_context).map_err(|_| QueueCodecError)?;
        let delivery = self
            .delivery
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| QueueCodecError)?;
        variables.insert(BRIEFING_VARIABLE.to_owned(), briefing);
        variables.insert(TURN_CONTEXT_VARIABLE.to_owned(), turn_context);
        if let Some(delivery) = delivery {
            variables.insert(DELIVERY_VARIABLE.to_owned(), delivery);
        } else {
            variables.remove(DELIVERY_VARIABLE);
        }
        Ok(())
    }

    /// Keep the complete reason ahead of context that would otherwise be shown
    /// on the next eligible delivery. Replaying an envelope cannot replace it.
    pub fn queue_denial_reason(&mut self, envelope_id: &str, reason: String) {
        let id = format!("denial:{envelope_id}");
        let queue = &mut self.briefing.components;
        if queue.iter().any(|component| component.id == id) {
            return;
        }
        let index = queue
            .iter()
            .position(|component| !component.id.starts_with("denial:"))
            .unwrap_or(queue.len());
        queue.insert(
            index,
            PendingComponent {
                id,
                parts: vec![("denial reason".to_owned(), reason.clone())],
                text: reason,
                message_ids: Vec::new(),
                staged_effects: Map::new(),
                plan_directive: None,
            },
        );
    }

    /// A promised continuation becomes durable briefing, in original order.
    pub fn preserve_turn_overflow(&mut self) {
        for component in std::mem::take(&mut self.turn_context.components) {
            self.briefing.enqueue(component);
        }
    }

    /// An allowed stop discards only the remaining ordinary transient turn
    /// context. It does not acknowledge promised briefing or delivery state.
    pub fn finish_allowing_stop(&mut self) {
        self.turn_context.components.clear();
    }

    /// Reclaim an existing legacy envelope's unacknowledged components before
    /// later briefing. A stale request cannot change another envelope's claim.
    pub fn requeue_delivery(&mut self, envelope_id: &str) -> bool {
        if self
            .delivery
            .as_ref()
            .map(|delivery| delivery.envelope_id.as_str())
            != Some(envelope_id)
        {
            return false;
        }
        let Some(delivery) = self.delivery.take() else {
            return false;
        };
        let mut claimed = delivery.components;
        for component in std::mem::take(&mut self.briefing.components) {
            claimed.enqueue(component);
        }
        self.briefing = claimed;
        true
    }
}

/// Mutate only the queue components represented by one acknowledged receipt.
/// Call within the receipt's session-variable transaction; an error leaves the
/// supplied map unchanged and must abort the receipt acknowledgement.
pub fn acknowledge_variables(
    variables: &mut Map<String, Value>,
    represented_ids: &[String],
) -> Result<bool, QueueCodecError> {
    if represented_ids.is_empty() {
        return Ok(false);
    }
    let mut state = PendingState::from_variables(variables)?;
    let mut changed = state.briefing.acknowledge(represented_ids);
    changed |= state.turn_context.acknowledge(represented_ids);
    if let Some(delivery) = &mut state.delivery {
        changed |= delivery.components.acknowledge(represented_ids);
        if delivery.components.pending().is_empty() {
            state.delivery = None;
        }
    }
    if changed {
        state.write_variables(variables)?;
    }
    Ok(changed)
}

/// Adapt a queue operation to the scoped variable mutation closure contract.
/// The caller provides storage atomicity; a read or codec failure requests no write.
pub fn mutate_state<T>(
    variables: &mut Map<String, Value>,
    mutator: impl FnOnce(&mut PendingState) -> (T, bool),
) -> (Result<T, QueueCodecError>, bool) {
    let mut state = match PendingState::from_variables(variables) {
        Ok(state) => state,
        Err(error) => return (Err(error), false),
    };
    let (value, changed) = mutator(&mut state);
    if changed && let Err(error) = state.write_variables(variables) {
        return (Err(error), false);
    }
    (Ok(value), changed)
}

#[cfg(test)]
mod tests;
