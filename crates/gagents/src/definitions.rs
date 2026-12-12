//! Pure decisions and variable deltas for definition activation.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

#[derive(Clone, Copy)]
pub struct ActivationPolicy<'a> {
    pub configured_base: Option<&'a str>,
    pub relaunch: bool,
    pub same_pin_noop: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ActivationDecision {
    Unchanged,
    RoleChangeRequiresRelaunch,
    Apply,
}

pub struct ActivationChange<'a> {
    pub agent: &'a str,
    pub changes: &'a Map<String, Value>,
    pub definition_variable_names: &'a BTreeSet<String>,
    pub overlays: &'a Map<String, Value>,
    pub expected_agent_type: Option<&'a str>,
    pub spawned: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ActivationTransition {
    Unchanged {
        current: Option<String>,
    },
    RoleChangeRequiresRelaunch {
        current: Option<String>,
    },
    Superseded {
        current: Option<String>,
    },
    Apply {
        delta: Map<String, Value>,
        identity_change: bool,
    },
}

pub fn activation_decision(
    _current: &Map<String, Value>,
    _agent: &str,
    _pin: &str,
    _policy: ActivationPolicy<'_>,
) -> ActivationDecision {
    ActivationDecision::Apply
}

pub fn activation_transition(
    _current: &Map<String, Value>,
    _change: ActivationChange<'_>,
    _policy: ActivationPolicy<'_>,
) -> ActivationTransition {
    ActivationTransition::Apply {
        delta: Map::new(),
        identity_change: false,
    }
}

pub fn definition_drift_line(
    _existing: &Map<String, Value>,
    _agent: &str,
    _new_pin: &str,
) -> Option<String> {
    None
}

pub fn colliding_variable_error(
    _caller: Option<&Map<String, Value>>,
    _changes: &Map<String, Value>,
    _extra: &Map<String, Value>,
    _is_reserved: impl Fn(&str) -> bool,
) -> Option<String> {
    None
}

pub fn activation_receipt(_status: &str, _current: Option<&str>, _agent: &str) -> Value {
    Value::Null
}
