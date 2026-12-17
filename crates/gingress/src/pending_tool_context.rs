//! Hook-owned context for a direct MCP call that re-enters before-tool policy.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use uuid::Uuid;

// Preserve the provider-side buffer size in workflows/tool_context.py.
const MAX_PENDING_PER_SCOPE: usize = 100;
const WRAPPER: &str = "mcp__gobby__call_tool";
const WRAPPER_PREFIXES: [&str; 3] = ["mcp__gobby__", "mcp_gobby_", "gobby__"];
const TOOL_ID_FIELDS: [&str; 9] = [
    "tool_use_id",
    "toolUseId",
    "tool_call_id",
    "toolCallId",
    "call_id",
    "callId",
    "item_id",
    "itemId",
    "id",
];

/// Identity checked by the hook or gateway admission path.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ContextScope {
    pub machine: Uuid,
    pub project: Uuid,
    pub session: Uuid,
    pub source: SessionSource,
}

/// Evidence available to the gateway from matching pending hook deliveries.
#[derive(Debug, Eq, PartialEq)]
pub enum PendingMatch {
    Absent,
    Unique { agent_id: Option<String> },
    Ambiguous,
}

/// The process-local cache shared by the ingress producer and the gateway reader.
#[derive(Default)]
pub struct PendingToolContexts {
    entries: Mutex<HashMap<ContextScope, VecDeque<PendingContext>>>,
}

struct PendingContext {
    call: ToolFingerprint,
    ids: Vec<String>,
    agent_id: Option<String>,
}

#[derive(PartialEq, Eq)]
struct ToolFingerprint {
    name: String,
    input: Map<String, Value>,
}

impl PendingToolContexts {
    /// Record one admitted hook's before-tool context.
    pub fn remember(&self, scope: ContextScope, data: &Map<String, Value>, agent_id: Option<&str>) {
        let Some(call) = fingerprint(data) else {
            return;
        };
        let context = PendingContext {
            call,
            ids: tool_ids(data).map(str::to_owned).collect(),
            agent_id: agent_id.filter(|id| !id.is_empty()).map(str::to_owned),
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = entries.entry(scope).or_default();
        if pending.len() == MAX_PENDING_PER_SCOPE {
            pending.pop_front();
        }
        pending.push_back(context);
    }

    /// Find matching pending hook context for a gateway call.
    pub fn lookup(&self, scope: ContextScope, data: &Map<String, Value>) -> PendingMatch {
        let Some(call) = fingerprint(data) else {
            return PendingMatch::Absent;
        };
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = entries.get(&scope) else {
            return PendingMatch::Absent;
        };
        let mut matches = pending.iter().filter(|context| context.call == call);
        match (matches.next(), matches.next()) {
            (Some(_), Some(_)) => PendingMatch::Ambiguous,
            (Some(context), None) => PendingMatch::Unique {
                agent_id: context.agent_id.clone(),
            },
            (None, _) => PendingMatch::Absent,
        }
    }

    /// Remove one uniquely identified pending entry after tool completion.
    pub fn complete(&self, scope: ContextScope, data: &Map<String, Value>) -> bool {
        let ids: Vec<_> = tool_ids(data).collect();
        let call = if ids.is_empty() {
            fingerprint(data)
        } else {
            None
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = entries.get_mut(&scope) else {
            return false;
        };
        let mut matches = pending.iter().enumerate().filter(|(_, context)| {
            if ids.is_empty() {
                call.as_ref() == Some(&context.call)
            } else {
                context.ids.iter().any(|id| ids.contains(&id.as_str()))
            }
        });
        let (Some((index, _)), None) = (matches.next(), matches.next()) else {
            return false;
        };
        pending.remove(index);
        if pending.is_empty() {
            entries.remove(&scope);
        }
        true
    }

    /// Retire all entries when the admitted hook scope ends.
    pub fn clear(&self, scope: ContextScope) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&scope);
    }
}

fn tool_ids(data: &Map<String, Value>) -> impl Iterator<Item = &str> {
    TOOL_ID_FIELDS
        .into_iter()
        .filter_map(|key| data.get(key).and_then(Value::as_str))
        .filter(|id| !id.is_empty())
}

fn fingerprint(data: &Map<String, Value>) -> Option<ToolFingerprint> {
    let name = ["tool_name", "toolName"]
        .into_iter()
        .filter_map(|key| data.get(key).and_then(Value::as_str))
        .find(|name| !name.is_empty())?;
    let mut input = ["tool_input", "toolInput"]
        .into_iter()
        .filter_map(|key| data.get(key).and_then(Value::as_object))
        .find(|input| !input.is_empty())
        .cloned()
        .unwrap_or_default();
    for key in ["arguments", "args"] {
        if let Some(arg) = input.get_mut(key)
            && let Some(text) = arg.as_str()
            && let Ok(Value::Object(decoded)) = serde_json::from_str(text)
        {
            *arg = Value::Object(decoded);
        }
    }
    if name == "call_tool"
        || WRAPPER_PREFIXES
            .into_iter()
            .any(|prefix| name.strip_prefix(prefix) == Some("call_tool"))
    {
        let arguments = input
            .remove("arguments")
            .or_else(|| input.remove("args"))
            .unwrap_or_else(|| Value::Object(Map::new()));
        input = Map::from_iter([
            (
                "server_name".into(),
                input.remove("server_name").unwrap_or(Value::Null),
            ),
            (
                "tool_name".into(),
                input.remove("tool_name").unwrap_or(Value::Null),
            ),
            ("arguments".into(), arguments),
        ]);
        return Some(ToolFingerprint {
            name: WRAPPER.into(),
            input,
        });
    }
    Some(ToolFingerprint {
        name: name.into(),
        input,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn scope() -> ContextScope {
        ContextScope {
            machine: Uuid::from_u128(1),
            project: Uuid::from_u128(2),
            session: Uuid::from_u128(3),
            source: SessionSource::Claude,
        }
    }

    fn delivery(input: Value) -> Map<String, Value> {
        input.as_object().expect("delivery fields").clone()
    }

    #[test]
    fn pending_context_uses_canonical_arguments_and_verified_scope() {
        let cache = PendingToolContexts::default();
        let scope = scope();
        let admitted = delivery(json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {
                "server_name": "fixture", "tool_name": "read", "session_id": "ignored",
                "args": "{\"b\":2,\"a\":1}"
            },
            "tool_use_id": "fixture-1"
        }));
        let direct = delivery(json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {
                "server_name": "fixture", "tool_name": "read", "arguments": {"a": 1, "b": 2}
            }
        }));
        assert_eq!(cache.lookup(scope, &direct), PendingMatch::Absent);
        cache.remember(scope, &admitted, Some("fixture-agent"));
        assert_eq!(
            cache.lookup(scope, &direct),
            PendingMatch::Unique {
                agent_id: Some("fixture-agent".into()),
            },
        );
        for other in [
            ContextScope {
                machine: Uuid::nil(),
                ..scope
            },
            ContextScope {
                project: Uuid::nil(),
                ..scope
            },
            ContextScope {
                session: Uuid::nil(),
                ..scope
            },
            ContextScope {
                source: SessionSource::Codex,
                ..scope
            },
        ] {
            assert_eq!(cache.lookup(other, &direct), PendingMatch::Absent);
            assert!(!cache.complete(other, &admitted));
        }
        assert!(cache.complete(scope, &delivery(json!({"toolUseId": "fixture-1"}))));
        assert_eq!(cache.lookup(scope, &direct), PendingMatch::Absent);
    }

    #[test]
    fn ambiguous_pending_context_requires_an_identifier_for_completion() {
        let cache = PendingToolContexts::default();
        let scope = scope();
        let call = delivery(json!({"tool_name": "Read", "tool_input": {"path": "fixture"}}));
        for (id, agent) in [("first", Some("fixture-agent")), ("second", None)] {
            let mut event = call.clone();
            event.insert("tool_use_id".into(), json!(id));
            cache.remember(scope, &event, agent);
        }
        assert_eq!(cache.lookup(scope, &call), PendingMatch::Ambiguous);
        assert!(!cache.complete(scope, &call));
        let mut unknown = call.clone();
        unknown.insert("tool_use_id".into(), json!("unmatched"));
        assert!(!cache.complete(scope, &unknown));
        assert!(cache.complete(scope, &delivery(json!({"tool_use_id": "second"}))));
        assert_eq!(
            cache.lookup(scope, &call),
            PendingMatch::Unique {
                agent_id: Some("fixture-agent".into()),
            },
        );
        cache.clear(scope);
        assert_eq!(cache.lookup(scope, &call), PendingMatch::Absent);
    }
}
