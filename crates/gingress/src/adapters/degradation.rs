//! Adapter degradation and the caller-supplied effects for context persistence.

use std::{
    borrow::Cow,
    collections::{HashSet, VecDeque},
    fmt,
};

use gobby_workflows::{engine::receipt_effects::StepTransitionNotice, event::HookResponse};
use serde::{Serialize, Serializer, ser::SerializeTuple};
use serde_json::Value;
use uuid::Uuid;

use super::capabilities::{ContextChannel, present_unsupported_response_fields};
use super::context_delivery::deliver_context;
use crate::envelope::nonempty_string;

#[derive(Debug, Eq, PartialEq)]
pub struct ContextPiece {
    pub part: String,
    pub body: String,
    pub number: usize,
    pub total: usize,
}

impl Serialize for ContextPiece {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let whole = self.number == 0;
        let mut row = serializer.serialize_tuple(if whole { 2 } else { 4 })?;
        row.serialize_element(&self.part)?;
        row.serialize_element(&self.body)?;
        if !whole {
            row.serialize_element(&self.number)?;
            row.serialize_element(&self.total)?;
        }
        row.end()
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextEffect {
    Report(String),
    /// Replace the carried queue. An empty list clears the session variable.
    Stage(Vec<ContextPiece>),
    /// Whole transition notices included in this rendered page.
    StepNoticesEmitted(Vec<Uuid>),
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextError {
    QueueUnavailable(Vec<String>),
    Unpageable(String),
    InsufficientPageRoom(String),
    Effect(String),
}

impl fmt::Display for ContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueUnavailable(labels) => write!(
                formatter,
                "additionalContext queue unavailable; parts not carried labels=[{}]",
                labels
                    .iter()
                    .map(|label| gobby_runtime::pystr::repr(label))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Unpageable(message)
            | Self::InsufficientPageRoom(message)
            | Self::Effect(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ContextError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterDegradationKind {
    DroppedField,
    ReroutedField,
    ContextPaged,
    ReasonCompacted,
    EmptyBlockSentinel,
    GracefulError,
}

/// Attributes and optional diagnostic detail for a caller's degradation sink.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct AdapterDegradation<'a> {
    pub provider: &'a str,
    pub hook_type: &'a str,
    pub kind: AdapterDegradationKind,
    pub response_field: &'a str,
    pub destination_channel: &'a str,
    pub detail: Option<&'a str>,
}

pub fn record_unsupported_response_fields(
    response: &Value,
    provider: &str,
    hook_type: Option<&str>,
    mut record: impl FnMut(AdapterDegradation<'_>),
) -> Vec<&'static str> {
    let fields =
        present_unsupported_response_fields(response, hook_type.map(|hook| (provider, hook)));
    for &response_field in &fields {
        record(AdapterDegradation {
            provider,
            hook_type: hook_type
                .filter(|name| !name.is_empty())
                .unwrap_or("unknown"),
            kind: AdapterDegradationKind::DroppedField,
            response_field,
            destination_channel: ContextChannel::None.as_str(),
            detail: None,
        });
    }
    fields
}

pub const CARRIED_CONTEXT_VARIABLE: &str = "_carried_context";

pub fn carried_context_variable(channel: &str) -> Option<Cow<'static, str>> {
    if channel == ContextChannel::None.as_str() {
        None
    } else if channel == ContextChannel::AdditionalContext.as_str() {
        Some(Cow::Borrowed(CARRIED_CONTEXT_VARIABLE))
    } else {
        Some(Cow::Owned(format!("{CARRIED_CONTEXT_VARIABLE}_{channel}")))
    }
}

pub fn page_context(
    fresh: &[(String, String)],
    pending: Option<Vec<ContextPiece>>,
    limit: usize,
    mut effect: impl FnMut(ContextEffect) -> Result<(), String>,
) -> Result<String, ContextError> {
    let queue_available = pending.is_some();
    let pending = pending.unwrap_or_default();
    let had_pending = !pending.is_empty();
    let queued_wholes: HashSet<_> = pending
        .iter()
        .filter(|piece| piece.number == 0)
        .map(|piece| (piece.part.as_str(), piece.body.as_str()))
        .collect();
    let new_pieces: VecDeque<_> = fresh
        .iter()
        .filter(|(part, body)| !queued_wholes.contains(&(part.as_str(), body.as_str())))
        .map(|(part, body)| ContextPiece {
            part: part.clone(),
            body: body.clone(),
            number: 0,
            total: 0,
        })
        .collect();
    let mut queue: VecDeque<_> = pending.into();
    queue.extend(new_pieces);
    let mut lengths = queue
        .iter()
        .filter(|piece| !piece.body.is_empty())
        .map(|piece| piece.text().chars().count());
    let aggregate = lengths.next().unwrap_or(0) + lengths.map(|length| 2 + length).sum::<usize>();
    let delivery = deliver_context(queue, limit)?;
    if !delivery.waiting.is_empty() && !queue_available {
        let mut labels = delivery.shipped;
        labels.extend(
            delivery
                .waiting
                .iter()
                .map(|piece| piece.label().into_owned()),
        );
        return Err(ContextError::QueueUnavailable(labels));
    }
    if aggregate > limit {
        effect(ContextEffect::Report(format!(
            "aggregate_len={aggregate} limit={limit} paged_parts={}",
            delivery.waiting.len()
        )))
        .map_err(ContextError::Effect)?;
    }
    if queue_available && (had_pending || !delivery.waiting.is_empty()) {
        effect(ContextEffect::Stage(delivery.waiting)).map_err(ContextError::Effect)?;
    }
    let emitted: Vec<_> = delivery
        .shipped
        .iter()
        .filter_map(|label| StepTransitionNotice::contributor_id(label))
        .collect();
    if !emitted.is_empty() {
        effect(ContextEffect::StepNoticesEmitted(emitted)).map_err(ContextError::Effect)?;
    }
    Ok(delivery.text)
}

pub struct PersistContext<'a, S> {
    pub session_id: Option<&'a str>,
    pub store: Option<S>,
}

pub struct HookManagerDatabases<D> {
    pub private: Option<D>,
    pub public: Option<D>,
    pub sessions: Option<D>,
}

pub fn persist_kwargs_from_hook_response<D, S>(
    metadata: &Value,
    databases: HookManagerDatabases<D>,
    make_store: impl FnOnce(D) -> S,
) -> PersistContext<'_, S> {
    PersistContext {
        session_id: nonempty_string(metadata.get("session_id")),
        store: databases
            .private
            .or(databases.public)
            .or(databases.sessions)
            .map(make_store),
    }
}

pub fn persist_kwargs_from_mapping<'a, S>(
    response: &'a Value,
    store: Option<S>,
    session_id: Option<&'a str>,
) -> PersistContext<'a, S> {
    PersistContext {
        session_id: nonempty_string(
            response
                .get("metadata")
                .and_then(|meta| meta.get("session_id")),
        )
        .or(session_id),
        store,
    }
}

pub fn carried_context<D, E>(
    database: Option<D>,
    read_queue: impl FnOnce(D) -> Result<Value, E>,
    report_read_failure: impl FnOnce(E),
) -> Option<Vec<ContextPiece>> {
    let raw = match read_queue(database?) {
        Ok(raw) => raw,
        Err(error) => {
            report_read_failure(error);
            return None;
        }
    };
    Some(
        raw.as_array()
            .into_iter()
            .flatten()
            .filter_map(carried_piece)
            .collect(),
    )
}

fn carried_piece(item: &Value) -> Option<ContextPiece> {
    let values = item.as_array()?;
    let (part, body, number, total) = match values.as_slice() {
        [part, body] => (part, body, 0, 0),
        [part, body, number, total] => {
            let number = page_number(number)?;
            let total = page_number(total)?;
            if number == 0 || number > total {
                return None;
            }
            (part, body, number, total)
        }
        _ => return None,
    };
    Some(ContextPiece {
        part: part.as_str()?.to_owned(),
        body: nonempty_string(Some(body))?.to_owned(),
        number,
        total,
    })
}

fn page_number(value: &Value) -> Option<usize> {
    let number = value.as_u64().or_else(|| value.as_bool().map(u64::from))?;
    usize::try_from(number).ok()
}

/// The shared degradation helper only examines presence, not field contents.
pub(super) fn present_response_fields(response: &HookResponse) -> Value {
    let fields = [
        ("auto_approve", response.auto_approve),
        (
            "context",
            response
                .context
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("decision", true),
        (
            "display_content",
            response
                .display_content
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("elicitation_action", response.elicitation_action.is_some()),
        (
            "elicitation_content",
            response
                .elicitation_content
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "elicitation_error",
            response
                .elicitation_error
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("metadata", !response.metadata.is_empty()),
        (
            "modified_input",
            response
                .modified_input
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "modify_args",
            response
                .modify_args
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "permission_decision",
            response.permission_decision.is_some(),
        ),
        (
            "reason",
            response
                .reason
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("retry", response.retry),
        (
            "system_message",
            response
                .system_message
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "trigger_action",
            response
                .trigger_action
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "updated_permissions",
            response
                .updated_permissions
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "watch_paths",
            response
                .watch_paths
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "worktree_path",
            response
                .worktree_path
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
    ];
    Value::Object(
        fields
            .into_iter()
            .filter(|(_, present)| *present)
            .map(|(name, _)| (name.into(), Value::Bool(true)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::ContextError;

    #[test]
    fn queue_unavailable_display_matches_python() {
        for (labels, expected) in [
            (
                vec!["response.context (page 1/2)", "response.context (page 2/2)"],
                "additionalContext queue unavailable; parts not carried \
                 labels=['response.context (page 1/2)', 'response.context (page 2/2)']",
            ),
            (
                vec![r"writer's\note"],
                r#"additionalContext queue unavailable; parts not carried labels=["writer's\\note"]"#,
            ),
            (
                vec![],
                "additionalContext queue unavailable; parts not carried labels=[]",
            ),
        ] {
            let error =
                ContextError::QueueUnavailable(labels.into_iter().map(str::to_owned).collect());
            assert_eq!(error.to_string(), expected);
        }
    }
}
