//! Before-tool calls kept until their after-tool arrives (`WorkflowToolContextMixin`,
//! src/gobby/workflows/tool_context.py): they mark a gateway call the hook already checked and
//! give an after-tool the fields it lacks.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::{Map, Value, json};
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
    /// The hook allowed this call unchanged. The agent id is the one every such call carries.
    Unique {
        agent_id: Option<String>,
    },
}

/// The process-local cache shared by the ingress producer and the gateway reader.
#[derive(Default)]
pub struct PendingToolContexts {
    entries: Mutex<HashMap<ContextScope, ScopeContexts>>,
    completions: Mutex<HashMap<ContextScope, VecDeque<ToolFingerprint>>>,
}

#[derive(Default)]
struct ScopeContexts {
    pending: VecDeque<Arc<PendingContext>>,
    /// The newest call with each id. Completing a call drops its ids, also where an older call
    /// shares one.
    by_id: HashMap<String, Arc<PendingContext>>,
}

#[derive(PartialEq)]
struct PendingContext {
    /// What an after-tool of this call may lack.
    fields: Map<String, Value>,
    ids: Vec<String>,
    call: ToolFingerprint,
    agent_id: Option<String>,
    /// The hook allowed the call with these arguments.
    admitted: bool,
}

#[derive(PartialEq, Eq)]
struct ToolFingerprint {
    name: String,
    input: Map<String, Value>,
}

impl ScopeContexts {
    fn push(&mut self, context: PendingContext) {
        let context = Arc::new(context);
        self.pending.push_back(Arc::clone(&context));
        if self.pending.len() > MAX_PENDING_PER_SCOPE
            && let Some(evicted) = self.pending.pop_front()
        {
            self.by_id
                .retain(|_, newest| !Arc::ptr_eq(newest, &evicted));
        }
        for id in &context.ids {
            self.by_id.insert(id.clone(), Arc::clone(&context));
        }
    }

    /// `_match_tool_context`: by id, else the newest of the same tool, else the newest.
    fn matching(&self, data: &Map<String, Value>) -> Option<Arc<PendingContext>> {
        if let Some(context) = tool_ids(data).find_map(|id| self.by_id.get(id)) {
            return Some(Arc::clone(context));
        }
        data.get("tool_name")
            .filter(|name| name.as_str().is_some_and(|name| !name.is_empty()))
            .and_then(|name| {
                self.pending
                    .iter()
                    .rev()
                    .find(|context| context.fields.get("tool_name") == Some(name))
            })
            .or_else(|| self.pending.back())
            .cloned()
    }

    fn forget(&mut self, context: &PendingContext) {
        if let Some(index) = self.pending.iter().position(|kept| **kept == *context) {
            self.pending.remove(index);
        }
        for id in &context.ids {
            self.by_id.remove(id);
        }
    }
}

impl PendingToolContexts {
    /// Record a before-tool call the hook allowed unchanged.
    pub fn remember(&self, scope: ContextScope, data: &Map<String, Value>, agent_id: Option<&str>) {
        self.store(scope, data, agent_id, true);
    }

    /// Record a before-tool call the hook allowed with other arguments. Its after-tool finds it,
    /// but it marks no gateway call.
    pub fn remember_rewritten(&self, scope: ContextScope, data: &Map<String, Value>) {
        self.store(scope, data, None, false);
    }

    fn store(
        &self,
        scope: ContextScope,
        data: &Map<String, Value>,
        agent_id: Option<&str>,
        admitted: bool,
    ) {
        if !is_agent_cli(scope.source) {
            return;
        }
        let Some(call) = fingerprint(data) else {
            return;
        };
        let context = PendingContext {
            fields: snapshot(data),
            ids: tool_ids(data).map(str::to_owned).collect(),
            call,
            agent_id: agent_id.filter(|id| !id.is_empty()).map(str::to_owned),
            admitted,
        };
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(scope)
            .or_default()
            .push(context);
    }

    /// Find matching pending hook context for a gateway call.
    pub fn lookup(&self, scope: ContextScope, data: &Map<String, Value>) -> PendingMatch {
        let Some(call) = fingerprint(data) else {
            return PendingMatch::Absent;
        };
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(contexts) = entries.get(&scope) else {
            return PendingMatch::Absent;
        };
        let mut matches = contexts
            .pending
            .iter()
            .filter(|context| context.admitted && context.call == call);
        let Some(first) = matches.next() else {
            return PendingMatch::Absent;
        };
        let agreed = matches.all(|context| context.agent_id == first.agent_id);
        PendingMatch::Unique {
            agent_id: first.agent_id.clone().filter(|_| agreed),
        }
    }

    /// Complete the call an after-tool belongs to and fill the fields `event` lacks from it.
    pub fn complete(&self, scope: ContextScope, event: &mut HookEvent) {
        let context = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(contexts) = entries.get_mut(&scope) else {
                return;
            };
            let Some(context) = contexts.matching(&event.data) else {
                return;
            };
            contexts.forget(&context);
            if contexts.pending.is_empty() {
                entries.remove(&scope);
            }
            context
        };
        if !needs_rehydration(&event.data) {
            return;
        }
        for (key, value) in &context.fields {
            if event.data.get(key).is_none_or(is_empty) {
                event.data.insert(key.clone(), value.clone());
            }
        }
        event
            .metadata
            .insert("_tool_context_rehydrated".into(), json!(true));
        event.metadata.insert(
            "_tool_context_rehydrated_source".into(),
            json!(event.source.as_str()),
        );
        if event.source == SessionSource::Codex {
            event
                .metadata
                .insert("_codex_tool_context_rehydrated".into(), json!(true));
        }
    }

    /// Record one gateway step completion, so the provider's own after-tool for the same call
    /// is a duplicate. Each mark is its own entry; past the cap the oldest is dropped.
    pub fn mark_direct_completion(&self, scope: ContextScope, data: &Map<String, Value>) {
        if !is_agent_cli(scope.source) {
            return;
        }
        let Some(call) = fingerprint(data) else {
            return;
        };
        let mut completions = self
            .completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let completed = completions.entry(scope).or_default();
        if completed.len() == MAX_PENDING_PER_SCOPE {
            completed.pop_front();
        }
        completed.push_back(call);
    }

    /// Number of pending completion marks in this scope, without reading their fingerprints.
    pub fn direct_completion_count(&self, scope: ContextScope) -> usize {
        self.completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&scope)
            .map_or(0, VecDeque::len)
    }

    /// Consume the oldest gateway step completion matching a provider after-tool, if any.
    pub fn consume_direct_completion(
        &self,
        scope: ContextScope,
        data: &Map<String, Value>,
    ) -> bool {
        let Some(call) = fingerprint(data) else {
            return false;
        };
        let mut completions = self
            .completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(completed) = completions.get_mut(&scope) else {
            return false;
        };
        let Some(index) = completed.iter().position(|marked| *marked == call) else {
            return false;
        };
        completed.remove(index);
        if completed.is_empty() {
            completions.remove(&scope);
        }
        true
    }

    /// Retire all entries when the admitted hook scope ends.
    pub fn clear(&self, scope: ContextScope) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&scope);
        self.completions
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

/// The sources whose hooks Python tracks (`_TOOL_CONTEXT_REHYDRATION_SOURCES`).
fn is_agent_cli(source: SessionSource) -> bool {
    matches!(
        source,
        SessionSource::Claude
            | SessionSource::Codex
            | SessionSource::Droid
            | SessionSource::Grok
            | SessionSource::Agy
    )
}

/// Python's `data.get(first) or data.get(second)`.
fn first_true<'a>(data: &'a Map<String, Value>, keys: [&str; 2]) -> Option<&'a Value> {
    keys.into_iter()
        .filter_map(|key| data.get(key))
        .find(|value| is_true(value))
}

/// Python's truth value of a JSON value.
fn is_true(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Python's `value in (None, "", {})`.
fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// `_snapshot_tool_context`, for data that has a fingerprint.
fn snapshot(data: &Map<String, Value>) -> Map<String, Value> {
    let name = first_true(data, ["tool_name", "toolName"]).map(|name| ("tool_name", name));
    let rest = ["tool_input", "mcp_server", "mcp_tool"]
        .into_iter()
        .chain(TOOL_ID_FIELDS)
        .filter_map(|key| Some((key, data.get(key)?)))
        .filter(|(_, value)| !value.is_null() && value.as_str() != Some(""));
    name.into_iter()
        .chain(rest)
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect()
}

/// `_needs_tool_rehydration`.
fn needs_rehydration(data: &Map<String, Value>) -> bool {
    let Some(name) = data
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
    else {
        return true;
    };
    data.get("tool_input").is_none_or(is_empty)
        || (name.starts_with("mcp__")
            && ["mcp_server", "mcp_tool"]
                .into_iter()
                .any(|key| !data.get(key).is_some_and(is_true)))
}

// fingerprint:
fn fingerprint(data: &Map<String, Value>) -> Option<ToolFingerprint> {
    let name = first_true(data, ["tool_name", "toolName"])?.as_str()?;
    let mut input = first_true(data, ["tool_input", "toolInput"])
        .and_then(Value::as_object)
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
            cache.clear(other);
        }
        assert_ne!(cache.lookup(scope, &direct), PendingMatch::Absent);
        cache.clear(scope);
        assert_eq!(cache.lookup(scope, &direct), PendingMatch::Absent);
    }

    /// `data.get("tool_name") or data.get("toolName")`: the first true value is taken, and only
    /// then its type is checked.
    #[test]
    fn a_field_of_another_type_is_not_replaced_by_its_second_spelling() {
        let cache = PendingToolContexts::default();
        let scope = scope();
        let call = delivery(json!({"tool_name": "Read", "tool_input": {"n": 1}}));
        cache.remember(
            scope,
            &delivery(json!({"tool_name": 5, "toolName": "Read", "tool_input": {"n": 1}})),
            None,
        );
        assert_eq!(cache.lookup(scope, &call), PendingMatch::Absent);
        cache.remember(
            scope,
            &delivery(json!({"tool_name": "Read", "tool_input": "text", "toolInput": {"n": 1}})),
            None,
        );
        assert_eq!(cache.lookup(scope, &call), PendingMatch::Absent);
        assert_ne!(
            cache.lookup(scope, &delivery(json!({"tool_name": "Read"}))),
            PendingMatch::Absent,
            "an input that is no object counts as empty",
        );
    }

    #[test]
    fn direct_completions_evict_the_oldest_past_the_cap() {
        let cache = PendingToolContexts::default();
        let scope = scope();
        let call = |n: usize| delivery(json!({"tool_name": "Read", "tool_input": {"n": n}}));
        for n in 0..=MAX_PENDING_PER_SCOPE {
            cache.mark_direct_completion(scope, &call(n));
        }
        assert!(
            !cache.consume_direct_completion(scope, &call(0)),
            "the oldest mark is evicted at the cap"
        );
        for n in 1..=MAX_PENDING_PER_SCOPE {
            assert!(cache.consume_direct_completion(scope, &call(n)), "mark {n}");
        }
    }

    #[test]
    fn direct_completions_are_consumed_once_each_within_their_scope() {
        let cache = PendingToolContexts::default();
        let scope = scope();
        let call = delivery(json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {"server_name": "fixture", "tool_name": "read", "args": "{\"a\":1}"}
        }));
        let provider = delivery(json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {
                "server_name": "fixture", "tool_name": "read", "arguments": {"a": 1},
                "session_id": "wrapper-context"
            }
        }));
        let other_arguments = delivery(json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {"server_name": "fixture", "tool_name": "read", "arguments": {"a": 2}}
        }));
        cache.mark_direct_completion(scope, &call);
        cache.mark_direct_completion(scope, &call);
        for other in [
            ContextScope {
                session: Uuid::nil(),
                ..scope
            },
            ContextScope {
                source: SessionSource::Codex,
                ..scope
            },
        ] {
            assert!(!cache.consume_direct_completion(other, &provider));
        }
        assert!(!cache.consume_direct_completion(scope, &other_arguments));
        assert!(cache.consume_direct_completion(scope, &provider));
        assert!(cache.consume_direct_completion(scope, &provider));
        assert!(!cache.consume_direct_completion(scope, &provider));
        cache.mark_direct_completion(scope, &call);
        cache.clear(scope);
        assert!(!cache.consume_direct_completion(scope, &provider));
    }
}
