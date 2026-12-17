//! Pure hook response composition, independent of session storage.

use gobby_workflows::event::{HookEventType, HookResponse};
use serde_json::{Map, Value};

/// Resolved session identifiers and context supplied by the lifecycle flow.
pub struct SessionStartResponseInput<'a> {
    pub session_id: Option<&'a str>,
    pub session_ref: Option<&'a str>,
    pub external_id: &'a str,
    pub parent_session_id: Option<&'a str>,
    pub machine_id: &'a str,
    pub project_id: Option<&'a str>,
    pub task_id: Option<&'a str>,
    pub additional_context: &'a [(String, String)],
    pub is_pre_created: bool,
    pub terminal_context: Option<&'a Map<String, Value>>,
}

fn optional_string(value: Option<&str>) -> Value {
    value.map(Value::from).unwrap_or(Value::Null)
}

/// Finalize diagnostic context for an eligible handler response.
pub fn apply_debug_echo(_event: HookEventType, _enabled: bool, _response: &mut HookResponse) {}

#[cfg(test)]
mod debug_echo_tests;

pub fn compose_session_response(input: SessionStartResponseInput<'_>) -> HookResponse {
    let session_ref = input.session_ref.or(input.session_id);
    let system_message = session_ref
        .filter(|reference| !reference.is_empty())
        .map(|reference| {
            if Some(reference) == input.session_id {
                format!("\nGobby Session ID: {reference}")
            } else {
                format!(
                    "\nGobby Session ID: {reference} ({})",
                    input.session_id.unwrap_or("None")
                )
            }
        });

    let mut context_parts = Vec::new();
    if let Some(parent) = input.parent_session_id.filter(|parent| !parent.is_empty()) {
        context_parts.push((
            "parent_session".to_owned(),
            format!("Parent session: {parent}"),
        ));
    }
    context_parts.extend(
        input
            .additional_context
            .iter()
            .filter(|(_, text)| !text.is_empty())
            .cloned(),
    );
    let context = (!context_parts.is_empty()).then(|| {
        context_parts
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    });

    let mut metadata = Map::from_iter([
        ("session_id".to_owned(), optional_string(input.session_id)),
        ("session_ref".to_owned(), optional_string(session_ref)),
        (
            "parent_session_id".to_owned(),
            optional_string(input.parent_session_id),
        ),
        ("machine_id".to_owned(), Value::from(input.machine_id)),
        ("project_id".to_owned(), optional_string(input.project_id)),
        ("external_id".to_owned(), Value::from(input.external_id)),
        ("task_id".to_owned(), optional_string(input.task_id)),
    ]);
    if input.is_pre_created {
        metadata.insert("is_pre_created".to_owned(), Value::Bool(true));
    }
    if let Some(terminal) = input.terminal_context {
        metadata.extend(
            terminal
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (format!("terminal_{key}"), value.clone())),
        );
    }
    HookResponse {
        system_message,
        context,
        context_parts,
        metadata,
        ..HookResponse::default()
    }
}

/// A resolved display row; task lookup and reconciliation belong to the caller.
pub struct ClaimedTaskInfo<'a> {
    pub reference: &'a str,
    pub status: &'a str,
    pub title: &'a str,
}

pub fn build_claimed_task_context(tasks: &[ClaimedTaskInfo<'_>], compact: bool) -> Option<String> {
    if tasks.is_empty() {
        return None;
    }
    if compact {
        let references = tasks
            .iter()
            .map(|task| format!("{} [{}]", task.reference, task.status))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!("Claimed task refs: {references}"));
    }
    let mut context = String::from(concat!(
        "\n## Claimed Tasks (Persisted)\n\n",
        "You have claimed the following tasks from a previous context. ",
        "These tasks are still assigned to you.\n"
    ));
    for task in tasks {
        context.push_str(&format!(
            "\n- {} [{}] {}",
            task.reference, task.status, task.title
        ));
    }
    Some(context)
}
