use std::path::Path;
use std::sync::LazyLock;

use gobby_core::json::{COMPACT, dumps};
use gobby_workflows::definitions::{ElicitationAction, PermissionDecision};
use gobby_workflows::event::{ContextPart, HookDecision, HookEvent, HookResponse};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Debug, Deserialize)]
pub(super) struct CorpusRow {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) hook_type: Option<String>,
    pub(super) payload: Option<Value>,
    pub(super) response: Option<Value>,
    pub(super) expect: Value,
    #[serde(skip)]
    pub(super) raw: Value,
}

pub(super) fn rows(file: &str) -> Vec<CorpusRow> {
    #[derive(Deserialize)]
    struct Corpus {
        cases: Vec<Value>,
    }

    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/adapters/cases")
        .join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    let corpus: Corpus = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()));
    corpus
        .cases
        .into_iter()
        .map(|raw| {
            let mut row: CorpusRow = serde_json::from_value(raw.clone())
                .unwrap_or_else(|error| panic!("invalid adapter row in {file}: {error}"));
            row.raw = raw;
            row
        })
        .collect()
}

/// Match the adapter recorder's event-only expect object.
pub(super) fn event_expect_json(event: &HookEvent) -> Value {
    let mut fields = json!({
        "event_type": event.event_type.as_str(),
        "session_id": event.session_id,
        "source": event.source.as_str(),
        "timestamp": "<volatile>",
        "data": event.data,
        "machine_id": event.machine_id,
        "cwd": event.cwd,
        "user_id": event.user_id,
        "project_id": event.project_id,
        "task_id": event.task_id,
        "workflow_id": event.workflow_id,
        "metadata": event.metadata,
    });
    let fields_map = fields.as_object_mut().expect("event fields are an object");
    for (name, value) in event.lifecycle.wire_fields() {
        let text = dumps(&value, COMPACT).expect("lifecycle fields are JSON scalars");
        let value = serde_json::from_str(&text).expect("lifecycle scalar is valid JSON");
        fields_map.insert(name, value);
    }
    scrub(&mut fields);
    json!({"event": fields})
}

fn scrub(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                match key.as_str() {
                    "latency_ms" | "timestamp" | "created_at" | "updated_at" | "duration_ms" => {
                        *value = json!("<volatile>");
                    }
                    _ => scrub(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::String(text) => {
            // These patterns and their order come from rules_recorder._scrub_text.
            static PATTERNS: LazyLock<[(Regex, &str); 5]> = LazyLock::new(|| {
                [
                    (r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}", "<uuid>"),
                    (r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[+-]\d{2}:?\d{2}|Z)?", "<timestamp>"),
                    (r"\b[0-9a-f]{16}\b", "<token>"),
                    (r"/(?:Users|home|private|tmp|var)/\S*", "<path>"),
                    (r"[A-Za-z]:\\\S*", "<path>"),
                ]
                .map(|(pattern, replacement)| (Regex::new(pattern).expect("valid scrub pattern"), replacement))
            });
            for (pattern, replacement) in PATTERNS.iter() {
                if let std::borrow::Cow::Owned(replaced) = pattern.replace_all(text, *replacement) {
                    *text = replaced;
                }
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordedPermission {
    Allow,
    Deny,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordedElicitation {
    Accept,
    Decline,
    Cancel,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RecordedResponse {
    decision: Option<String>,
    context: Option<String>,
    system_message: Option<String>,
    reason: Option<String>,
    display_content: Option<String>,
    modified_input: Option<Map<String, Value>>,
    auto_approve: bool,
    permission_decision: Option<RecordedPermission>,
    updated_permissions: Option<Vec<Map<String, Value>>>,
    retry: bool,
    watch_paths: Option<Vec<String>>,
    worktree_path: Option<String>,
    elicitation_action: Option<RecordedElicitation>,
    elicitation_content: Option<Map<String, Value>>,
    elicitation_error: Option<String>,
    modify_args: Option<Map<String, Value>>,
    trigger_action: Option<String>,
    metadata: Map<String, Value>,
    context_parts: Vec<ContextPart>,
}

pub(super) fn response_from_row(row: &Value) -> HookResponse {
    if let Some(response) = row.get("response") {
        let recorded: RecordedResponse = serde_json::from_value(response.clone())
            .unwrap_or_else(|error| panic!("invalid response for {}: {error}", row["id"]));
        return HookResponse {
            decision: recorded
                .decision
                .as_deref()
                .map_or(HookDecision::Allow, |name| {
                    HookDecision::from_wire(name)
                        .unwrap_or_else(|| panic!("invalid decision {name:?} for {}", row["id"]))
                }),
            context: recorded.context,
            system_message: recorded.system_message,
            reason: recorded.reason,
            display_content: recorded.display_content,
            modified_input: recorded.modified_input,
            auto_approve: recorded.auto_approve,
            permission_decision: recorded.permission_decision.map(|value| match value {
                RecordedPermission::Allow => PermissionDecision::Allow,
                RecordedPermission::Deny => PermissionDecision::Deny,
            }),
            updated_permissions: recorded.updated_permissions,
            retry: recorded.retry,
            watch_paths: recorded.watch_paths,
            worktree_path: recorded.worktree_path,
            elicitation_action: recorded.elicitation_action.map(|value| match value {
                RecordedElicitation::Accept => ElicitationAction::Accept,
                RecordedElicitation::Decline => ElicitationAction::Decline,
                RecordedElicitation::Cancel => ElicitationAction::Cancel,
            }),
            elicitation_content: recorded.elicitation_content,
            elicitation_error: recorded.elicitation_error,
            modify_args: recorded.modify_args,
            trigger_action: recorded.trigger_action,
            metadata: recorded.metadata,
            context_parts: recorded.context_parts,
        };
    }
    let decision = match row.get("verdict").and_then(Value::as_str) {
        Some("allow") => HookDecision::Allow,
        Some("block") => HookDecision::Block,
        _ => panic!("invalid Git verdict for {}", row["id"]),
    };
    HookResponse {
        decision,
        reason: serde_json::from_value(row["reason"].clone())
            .unwrap_or_else(|error| panic!("invalid Git reason for {}: {error}", row["id"])),
        ..HookResponse::default()
    }
}
