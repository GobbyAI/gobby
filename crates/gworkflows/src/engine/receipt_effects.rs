//! The receipt-local wire payload and its merge (`receipt_effects.py` `merge_staged_payloads`).

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::event::ContextPart;

/// Stored session queue written by the step transition owner.
pub const PENDING_STEP_TRANSITION_NOTICE: &str = "enforce_pending_step_transition_notice";

#[derive(Deserialize, Serialize)]
pub struct StepTransitionNotice {
    pub id: Uuid,
    pub text: String,
}

impl StepTransitionNotice {
    const CONTRIBUTOR_PREFIX: &str = "step_transition:";

    /// Identify a whole notice contributor. A paged label is intentionally excluded.
    pub fn contributor_id(label: &str) -> Option<Uuid> {
        label.strip_prefix(Self::CONTRIBUTOR_PREFIX)?.parse().ok()
    }

    fn into_context(self) -> ContextPart {
        (
            format!("{}{id}", Self::CONTRIBUTOR_PREFIX, id = self.id),
            self.text,
        )
    }
}

/// Python-compatible staged values. Field validation belongs to the receipt consumer:
/// a malformed known value must not prevent reading the other fields of a stored payload.
/// A present `null` stays `Some(Value::Null)`, so it round-trips and overwrites on merge as
/// Python's `None` does; only a missing key is `None`.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StagedEffects {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_id: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub grok_context_ids: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_message_ids: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_message_session_id: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_variables: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub append_set_variables: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub startup_context: Option<Value>,
    /// Candidate identities from the rule pass or confirmed identities in a stored receipt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_transition_notice_ids: Vec<Uuid>,
    /// The current native renderer confirmed the candidate identities.
    #[serde(skip)]
    pub step_transition_notices_rendered: bool,
    /// The direct after pass processed the current step without losing its instance version.
    #[serde(skip)]
    pub direct_step_processed: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl StagedEffects {
    /// Bind the current response's notice effects to the contributors actually rendered.
    pub fn retain_rendered_step_notices(&mut self, emitted: &[Uuid]) {
        self.step_transition_notice_ids
            .retain(|id| emitted.contains(id));
        self.step_transition_notices_rendered = !self.step_transition_notice_ids.is_empty();
    }

    pub(crate) fn step_notice_context(
        &mut self,
        session: Option<Uuid>,
        pending: Vec<StepTransitionNotice>,
        immediate: Option<String>,
    ) -> Vec<ContextPart> {
        if let Some(session) = session
            && !pending.is_empty()
        {
            let bound = Value::String(session.to_string());
            if self.session_id.as_ref().is_none_or(|id| *id == bound) {
                self.session_id = Some(bound);
                self.step_transition_notice_ids = pending.iter().map(|notice| notice.id).collect();
            }
        }
        pending
            .into_iter()
            .map(StepTransitionNotice::into_context)
            .chain(immediate.map(|text| ("step_transition".into(), text)))
            .collect()
    }

    /// Merge `incoming` over `self` without clobbering sibling keys. `session_variables` is a
    /// shallow update, `append_set_variables` appends unique non-empty strings per name, and
    /// `pending_message_ids` appends unseen ids; every other supplied value, `null` included,
    /// replaces the current one. Neither input changes.
    pub fn merge(&self, incoming: &StagedEffects) -> StagedEffects {
        let mut merged = self.clone();
        merged.direct_step_processed |= incoming.direct_step_processed;
        let known = [
            (&mut merged.session_id, &incoming.session_id, Kind::Plain),
            (
                &mut merged.grok_context_ids,
                &incoming.grok_context_ids,
                Kind::Plain,
            ),
            (
                &mut merged.pending_message_ids,
                &incoming.pending_message_ids,
                Kind::Messages,
            ),
            (
                &mut merged.pending_message_session_id,
                &incoming.pending_message_session_id,
                Kind::Plain,
            ),
            (
                &mut merged.session_variables,
                &incoming.session_variables,
                Kind::Variables,
            ),
            (
                &mut merged.append_set_variables,
                &incoming.append_set_variables,
                Kind::Appends,
            ),
            (
                &mut merged.startup_context,
                &incoming.startup_context,
                Kind::Plain,
            ),
        ];
        for (slot, value, kind) in known {
            if let Some(value) = value {
                *slot = Some(merge_value(kind, slot.take(), value));
            }
        }
        for (key, value) in &incoming.extra {
            merged.extra.insert(key.clone(), value.clone());
        }
        if !incoming.step_transition_notice_ids.is_empty() {
            merged.step_transition_notice_ids = incoming.step_transition_notice_ids.clone();
            merged.step_transition_notices_rendered = incoming.step_transition_notices_rendered;
        }
        merged
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Plain,
    Variables,
    Appends,
    Messages,
}

fn merge_value(kind: Kind, current: Option<Value>, incoming: &Value) -> Value {
    match (kind, incoming) {
        (Kind::Variables, Value::Object(update)) => {
            let mut combined = object(current);
            combined.extend(
                update
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            Value::Object(combined)
        }
        (Kind::Appends, Value::Object(update)) => {
            let mut combined = object(current);
            for (name, raw) in update {
                if name.is_empty() {
                    continue;
                }
                let mut values = string_list(combined.get(name));
                for item in string_list(Some(raw)) {
                    if !values.contains(&item) {
                        values.push(item);
                    }
                }
                combined.insert(name.clone(), Value::Array(values));
            }
            Value::Object(combined)
        }
        (Kind::Messages, Value::Array(update)) => {
            let mut ids = match current {
                Some(Value::Array(ids)) => ids,
                _ => Vec::new(),
            };
            for item in update {
                if !ids.contains(item) {
                    ids.push(item.clone());
                }
            }
            Value::Array(ids)
        }
        _ => incoming.clone(),
    }
}

fn object(value: Option<Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Unique non-empty strings in order; a non-list is empty. Non-string items take their JSON
/// text, an ordinary coercion that claims no parity with Python's `str()` beyond strings.
fn string_list(value: Option<&Value>) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(Value::Array(raw)) = value {
        for item in raw {
            let text = match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            if text.is_empty() {
                continue;
            }
            let text = Value::String(text);
            if !items.contains(&text) {
                items.push(text);
            }
        }
    }
    items
}
