//! Hook-owned context for a direct MCP call that re-enters before-tool policy.

use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use uuid::Uuid;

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
    _stub: (),
}

impl PendingToolContexts {
    /// Record one admitted hook's before-tool context.
    pub fn remember(
        &self,
        _scope: ContextScope,
        _data: &Map<String, Value>,
        _agent_id: Option<&str>,
    ) {
    }

    /// Find matching pending hook context for a gateway call.
    pub fn lookup(&self, _scope: ContextScope, _data: &Map<String, Value>) -> PendingMatch {
        PendingMatch::Absent
    }

    /// Remove one uniquely identified pending entry after tool completion.
    pub fn complete(&self, _scope: ContextScope, _data: &Map<String, Value>) -> bool {
        false
    }

    /// Retire all entries when the admitted hook scope ends.
    pub fn clear(&self, _scope: ContextScope) {}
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
