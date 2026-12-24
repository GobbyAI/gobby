//! The lifecycle's working variables and the write-set it reports as `eager_changes`.
//!
//! `vars` is the view every later step reads: observers, enforcement, the pass and the replay.
//! `eager` holds every top-level key this event wrote, with its final value, whether or not the
//! value equals the loaded one (ruling 1b0ed9c1). The green 12 driver filters it once against
//! the snapshot it loaded, keeping new or changed keys and dropping staged on-receipt keys.
//!
//! A top-level pop removes the key from the view and from `eager`; how a pop is reported is
//! not ruled yet (green10/pop-table.md).
//!
//! The blocked-tool state of the agent context that issued the event lives in the flat
//! variables for the main agent and under `_last_blocked_scopes.<context>` for a subagent
//! (block_batching.py:69-85). A scoped write reports the whole `_last_blocked_scopes` value.

use serde_json::{Map, Value};
use uuid::Uuid;

/// block_batching.py:30.
pub(in crate::engine) const BLOCK_SCOPES: &str = "_last_blocked_scopes";
/// block_batching.py:27.
const AGENT_CONTEXT_KEYS: [&str; 2] = ["agent_id", "subagent_id"];

pub(super) struct State {
    pub(super) vars: Map<String, Value>,
    pub(super) eager: Map<String, Value>,
    /// Receipt-time values. The driver reads the live write-set for audit before filtering them.
    pub(super) receipt_variables: Map<String, Value>,
    pub(super) session_id: Option<Uuid>,
    pub(super) step_baseline: Map<String, Value>,
    /// The task id the claim observer saw (observers.py:256), for the persistence fence.
    pub(super) observed_claim: Option<String>,
    context: String,
}

impl State {
    pub(super) fn new(
        vars: Map<String, Value>,
        data: &Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> Self {
        Self {
            vars,
            eager: Map::new(),
            receipt_variables: Map::new(),
            session_id,
            step_baseline: Map::new(),
            observed_claim: None,
            context: agent_context_key(data),
        }
    }

    /// A subagent context named by the payload (`subagent_stop` needs to know).
    pub(super) fn has_agent_context(&self) -> bool {
        !self.context.is_empty()
    }

    /// An observer delta or the pass's own variable writes: view and write-set.
    pub(super) fn absorb(&mut self, changes: Map<String, Value>) {
        for (key, value) in changes {
            self.vars.insert(key.clone(), value.clone());
            self.eager.insert(key, value);
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<&Value> {
        self.vars.get(key)
    }

    /// A flat session variable write.
    pub(super) fn set(&mut self, key: &str, value: Value) {
        self.eager.insert(key.to_owned(), value.clone());
        self.vars.insert(key.to_owned(), value);
    }

    /// A flat session variable pop (`variables.pop(key, default)`), returning the old value.
    pub(super) fn pop(&mut self, key: &str) -> Option<Value> {
        self.eager.remove(key);
        self.vars.remove(key)
    }

    /// `block_scope` (block_batching.py:69-85): the issuing context's slot exists afterwards.
    /// Python creates it on the first `evaluation.block_state` read (core.py:421); creating or
    /// replacing a slot is a write, finding one is not.
    pub(super) fn ensure_scope(&mut self) {
        if self.context.is_empty() {
            return;
        }
        let mut created = false;
        let scopes = self.vars.entry(BLOCK_SCOPES).or_insert(Value::Null);
        if !scopes.is_object() {
            *scopes = Value::Object(Map::new());
            created = true;
        }
        if let Some(scopes) = scopes.as_object_mut() {
            let scope = scopes.entry(self.context.clone()).or_insert(Value::Null);
            if !scope.is_object() {
                *scope = Value::Object(Map::new());
                created = true;
            }
        }
        if created {
            self.report_scopes();
        }
    }

    pub(super) fn scope_get(&self, key: &str) -> Option<&Value> {
        self.scope()?.get(key)
    }

    pub(super) fn scope_set(&mut self, key: &str, value: Value) {
        if self.context.is_empty() {
            self.set(key, value);
            return;
        }
        if let Some(scope) = self.scope_mut() {
            scope.insert(key.to_owned(), value);
        }
        self.report_scopes();
    }

    /// A pop inside the block scope. Scoped, the whole scopes value is a write.
    pub(super) fn scope_pop(&mut self, key: &str) {
        if self.context.is_empty() {
            self.pop(key);
            return;
        }
        if let Some(scope) = self.scope_mut() {
            scope.remove(key);
        }
        self.report_scopes();
    }

    /// `drop_block_scope` (block_batching.py:88-92).
    pub(super) fn drop_scope(&mut self) {
        let context = self.context.clone();
        if let Some(scopes) = self
            .vars
            .get_mut(BLOCK_SCOPES)
            .and_then(Value::as_object_mut)
        {
            scopes.remove(&context);
            self.report_scopes();
        }
    }

    /// The block scope (`evaluation.block_state`): the agent context's slot, or the variables.
    pub(super) fn scope(&self) -> Option<&Map<String, Value>> {
        if self.context.is_empty() {
            return Some(&self.vars);
        }
        self.vars
            .get(BLOCK_SCOPES)?
            .as_object()?
            .get(&self.context)?
            .as_object()
    }

    fn scope_mut(&mut self) -> Option<&mut Map<String, Value>> {
        if self.context.is_empty() {
            return Some(&mut self.vars);
        }
        self.vars
            .get_mut(BLOCK_SCOPES)?
            .as_object_mut()?
            .get_mut(&self.context)?
            .as_object_mut()
    }

    fn report_scopes(&mut self) {
        if let Some(scopes) = self.vars.get(BLOCK_SCOPES) {
            self.eager.insert(BLOCK_SCOPES.to_owned(), scopes.clone());
        }
    }
}

/// `agent_context_key` (block_batching.py:38-44).
pub(in crate::engine) fn agent_context_key(data: &Map<String, Value>) -> String {
    AGENT_CONTEXT_KEYS
        .iter()
        .filter_map(|key| data.get(*key).and_then(Value::as_str))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Python truthiness of a JSON value.
pub(in crate::engine) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// `int(value or 0)` for the integer counters; a non-integer reads as 0
/// (docs/port/record.md, RULE-1B debt).
pub(super) fn count(value: Option<&Value>) -> i64 {
    value.and_then(Value::as_i64).unwrap_or(0)
}
