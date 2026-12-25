//! Pure decisions and variable deltas for definition activation.

use std::collections::BTreeSet;

use gobby_sessions::variables::{EDIT_LEDGERS, OPERATOR_RECORDS};
use serde_json::{Map, Value, json};

const ALWAYS_REAPPLY: &[&str] = &[
    "_agent_type",
    "_active_rule_names",
    "_active_skill_names",
    "_skill_format",
    "_agent_blocked_tools",
    "_agent_blocked_mcp_tools",
    "is_spawned_agent",
    "_agent_definition_hash",
    "_agent_definition_keys",
    "_agent_definition_explicit_keys",
];

/// Configuration and caller intent for a definition activation.
#[derive(Clone, Copy)]
pub struct ActivationPolicy<'a> {
    /// The configured base agent, which can be replaced on first activation.
    pub configured_base: Option<&'a str>,
    /// Whether this transition is part of a relaunch.
    pub relaunch: bool,
    /// Whether activating the same agent and pin leaves state unchanged.
    pub same_pin_noop: bool,
}

/// The result of checking the definition against the current session state.
#[derive(Debug, PartialEq, Eq)]
pub enum ActivationDecision {
    /// The same agent and pin are already active.
    Unchanged,
    /// Switching from the current role requires a relaunch.
    RoleChangeRequiresRelaunch,
    /// The caller may apply the definition changes.
    Apply,
}

/// Resolved definition inputs and the identity the caller observed before activation.
pub struct ActivationChange<'a> {
    /// The definition name to activate.
    pub agent: &'a str,
    /// Variables from the resolved definition, including its pin and key lists.
    pub changes: &'a Map<String, Value>,
    /// Definition-owned variables that replace any stored value.
    pub definition_variable_names: &'a BTreeSet<String>,
    /// Changes that take precedence over the definition delta.
    pub overlays: &'a Map<String, Value>,
    /// The agent type observed before resolution. Missing and null both read as `None`.
    pub expected_agent_type: Option<&'a str>,
    /// Whether the session belongs to a spawned agent.
    pub spawned: bool,
}

/// The outcome of rechecking the observed identity and computing the activation delta.
#[derive(Debug, PartialEq, Eq)]
pub enum ActivationTransition {
    /// The same definition is already active.
    Unchanged {
        /// The stored agent name.
        current: Option<String>,
    },
    /// The active role cannot change until relaunch.
    RoleChangeRequiresRelaunch {
        /// The stored agent name.
        current: Option<String>,
    },
    /// The stored agent no longer matches the caller's observed identity.
    Superseded {
        /// The stored agent name, if present.
        current: Option<String>,
    },
    /// A delta is ready for the caller to merge.
    Apply {
        /// Variables to write, including nulls for keys withdrawn by an identity change.
        delta: Map<String, Value>,
        /// Whether the caller must discard the previous step instances.
        identity_change: bool,
    },
}

fn stored_text<'a>(variables: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    variables.get(key).and_then(Value::as_str)
}

fn has_other_agent(current: &Map<String, Value>, agent: &str) -> bool {
    match current.get("_agent_type") {
        None | Some(Value::Null) => false,
        Some(Value::String(name)) => !name.is_empty() && name != agent,
        // A corrupt stored role still occupies the seat.
        Some(_) => true,
    }
}

/// Check for an unchanged pin first, then reject a role change without relaunch.
pub fn activation_decision(
    current: &Map<String, Value>,
    agent: &str,
    pin: &str,
    policy: ActivationPolicy<'_>,
) -> ActivationDecision {
    decide(current, agent, Some(pin), policy)
}

fn decide(
    current: &Map<String, Value>,
    agent: &str,
    pin: Option<&str>,
    policy: ActivationPolicy<'_>,
) -> ActivationDecision {
    let current_agent = stored_text(current, "_agent_type");
    if policy.same_pin_noop
        && current_agent == Some(agent)
        && pin.is_some_and(|pin| stored_text(current, "_agent_definition_hash") == Some(pin))
    {
        return ActivationDecision::Unchanged;
    }
    if !policy.relaunch
        && has_other_agent(current, agent)
        && current_agent
            .is_none_or(|name| name != "default" && Some(name) != policy.configured_base)
    {
        return ActivationDecision::RoleChangeRequiresRelaunch;
    }
    ActivationDecision::Apply
}

/// Check for supersession before evaluating activation policy or computing any writes.
pub fn activation_transition(
    current: &Map<String, Value>,
    change: ActivationChange<'_>,
    policy: ActivationPolicy<'_>,
) -> ActivationTransition {
    let current_agent = stored_text(current, "_agent_type");
    let stored = current.get("_agent_type").filter(|value| !value.is_null());
    if stored.map(Value::as_str) != change.expected_agent_type.map(Some) {
        return ActivationTransition::Superseded {
            current: current_agent.map(str::to_owned),
        };
    }
    let pin = stored_text(change.changes, "_agent_definition_hash");
    match decide(current, change.agent, pin, policy) {
        ActivationDecision::Unchanged => ActivationTransition::Unchanged {
            current: current_agent.map(str::to_owned),
        },
        ActivationDecision::RoleChangeRequiresRelaunch => {
            ActivationTransition::RoleChangeRequiresRelaunch {
                current: current_agent.map(str::to_owned),
            }
        }
        ActivationDecision::Apply => {
            let identity_change = !change.spawned && has_other_agent(current, change.agent);
            ActivationTransition::Apply {
                delta: activation_delta(current, &change, pin, identity_change),
                identity_change,
            }
        }
    }
}

fn activation_delta(
    current: &Map<String, Value>,
    change: &ActivationChange<'_>,
    pin: Option<&str>,
    identity_change: bool,
) -> Map<String, Value> {
    let protected = |key: &str| EDIT_LEDGERS.contains(&key) || OPERATOR_RECORDS.contains(&key);
    let skipped: Vec<_> = change
        .definition_variable_names
        .iter()
        .filter(|name| protected(name))
        .collect();
    if !skipped.is_empty() {
        tracing::warn!(
            definition = change.agent,
            ?skipped,
            "Definition declares protected records; activation leaves them unchanged"
        );
    }
    let mut delta: Map<String, Value> = change
        .changes
        .iter()
        .filter(|(key, _)| !protected(key))
        .filter(|(key, _)| {
            ALWAYS_REAPPLY.contains(&key.as_str())
                || change.definition_variable_names.contains(key.as_str())
                || !current.contains_key(key.as_str())
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    let mut keys = definition_keys(change.changes, "_agent_definition_keys");
    let previous = definition_keys(current, "_agent_definition_keys");
    if identity_change {
        delta.extend(
            previous
                .difference(&keys)
                .filter(|key| !protected(key))
                .map(|key| (key.to_string(), Value::Null)),
        );
        if let Some(value) = change.changes.get("step_workflow_complete") {
            delta.insert("step_workflow_complete".into(), value.clone());
        }
    } else {
        keys.extend(previous);
        let mut explicit = definition_keys(current, "_agent_definition_explicit_keys");
        explicit.extend(definition_keys(
            change.changes,
            "_agent_definition_explicit_keys",
        ));
        delta.insert("_agent_definition_explicit_keys".into(), json!(explicit));
    }
    delta.insert("_agent_definition_keys".into(), json!(keys));
    delta.extend(change.overlays.clone());

    if stored_text(current, "_persona_name").is_some_and(|name| !name.is_empty())
        && !change.overlays.contains_key("_persona_name")
    {
        delta.remove("_active_skill_names");
        delta.remove("_skill_format");
    }
    if let Some(drift) = pin.and_then(|pin| definition_drift_line(current, change.agent, pin)) {
        delta.insert("_agent_definition_drift".into(), Value::String(drift));
        delta.insert("_agent_identity_reinject".into(), Value::Bool(true));
    } else if identity_change {
        delta.insert("_agent_definition_drift".into(), Value::Null);
    }
    delta
}

fn definition_keys<'a>(variables: &'a Map<String, Value>, key: &str) -> BTreeSet<&'a str> {
    variables
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// Describe a pin change for the same agent after its first activation.
pub fn definition_drift_line(
    existing: &Map<String, Value>,
    agent: &str,
    new_pin: &str,
) -> Option<String> {
    let old_pin = stored_text(existing, "_agent_definition_hash")?;
    if stored_text(existing, "_agent_type") != Some(agent) || old_pin == new_pin {
        return None;
    }
    let old: String = old_pin.chars().take(12).collect();
    let new: String = new_pin.chars().take(12).collect();
    Some(format!(
        "Definition `{agent}` changed since this session activated it (`{old}` → `{new}`); the current definition now applies."
    ))
}

/// Report caller keys that are reserved or owned by the definition or its overlays.
pub fn colliding_variable_error(
    caller: Option<&Map<String, Value>>,
    changes: &Map<String, Value>,
    extra: &Map<String, Value>,
    is_reserved: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut blocked: Vec<&str> = caller?
        .keys()
        .map(String::as_str)
        .filter(|key| is_reserved(key) || changes.contains_key(*key) || extra.contains_key(*key))
        .collect();
    if blocked.is_empty() {
        return None;
    }
    blocked.sort_unstable();
    Some(format!(
        "Caller variables collide with reserved or definition-owned keys: {}",
        blocked.join(", ")
    ))
}

/// Render the unchanged, superseded, or relaunch-required activation receipt.
pub fn activation_receipt(status: &str, current: Option<&str>, agent: &str) -> Value {
    let current = current.unwrap_or("None");
    match status {
        "unchanged" => json!({"success": true, "status": status, "agent": agent}),
        "superseded" => json!({
            "success": false,
            "error_code": "activation_superseded",
            "error": format!("Activation superseded by agent '{current}'"),
        }),
        _ => json!({
            "success": false,
            "error_code": "role_change_requires_relaunch",
            "error": format!("Agent '{current}' cannot switch to '{agent}' without a relaunch"),
        }),
    }
}

/// Render a workspace refusal without exposing private diagnostic text.
pub fn workspace_unavailable_receipt() -> Value {
    json!({
        "success": false,
        "error_code": "workspace_unavailable",
        "error": "Agent workspace is unavailable"
    })
}
