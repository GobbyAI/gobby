use std::collections::BTreeSet;

use gobby_agents::definitions::{
    ActivationChange, ActivationDecision, ActivationPolicy, ActivationTransition,
    activation_decision, activation_receipt, activation_transition, colliding_variable_error,
    definition_drift_line,
};
use gobby_agents::personas::persona_changes;
use serde_json::{Map, Value, json};

const AGENT: &str = "synthetic-seat";
const OLD_AGENT: &str = "synthetic-previous";
const PIN: &str = "fedcba9876543210";
const OLD_PIN: &str = "0123456789abcdef";
const POLICY: ActivationPolicy<'_> = ActivationPolicy {
    configured_base: None,
    relaunch: false,
    same_pin_noop: true,
};

fn vars(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        unreachable!("inline variables must be a JSON object")
    };
    map
}

fn transition(
    current: Value,
    changes: Value,
    definition_names: &[&str],
    overlays: Value,
    expected: Option<&str>,
    spawned: bool,
    policy: ActivationPolicy<'_>,
) -> ActivationTransition {
    activation_transition(
        &vars(current),
        ActivationChange {
            agent: AGENT,
            changes: &vars(changes),
            definition_variable_names: &definition_names
                .iter()
                .map(|name| (*name).into())
                .collect(),
            overlays: &vars(overlays),
            expected_agent_type: expected,
            spawned,
        },
        policy,
    )
}

fn applied(delta: Value, identity_change: bool) -> ActivationTransition {
    ActivationTransition::Apply {
        delta: vars(delta),
        identity_change,
    }
}

#[test]
fn activation_unchanged_for_same_agent_and_pin() {
    let current = json!({"_agent_type": AGENT, "_agent_definition_hash": PIN});
    assert_eq!(
        activation_decision(&vars(current.clone()), AGENT, PIN, POLICY),
        ActivationDecision::Unchanged
    );
    assert_eq!(
        transition(
            current,
            json!({"_agent_definition_hash": PIN}),
            &[],
            json!({"synthetic_overlay": true}),
            Some(AGENT),
            false,
            POLICY,
        ),
        ActivationTransition::Unchanged {
            current: Some(AGENT.into())
        }
    );
    assert_eq!(
        activation_receipt("unchanged", Some(AGENT), AGENT),
        json!({"success": true, "status": "unchanged", "agent": AGENT})
    );
    assert_eq!(
        activation_decision(
            &vars(json!({"_agent_type": AGENT, "_agent_definition_hash": PIN})),
            AGENT,
            PIN,
            ActivationPolicy {
                same_pin_noop: false,
                ..POLICY
            },
        ),
        ActivationDecision::Apply
    );
}

#[test]
fn activation_refuses_role_change_without_relaunch() {
    let current = vars(json!({"_agent_type": OLD_AGENT}));
    assert_eq!(
        activation_decision(&current, AGENT, PIN, POLICY),
        ActivationDecision::RoleChangeRequiresRelaunch
    );
    assert_eq!(
        transition(
            json!({"_agent_type": OLD_AGENT}),
            json!({"_agent_definition_hash": PIN}),
            &[],
            json!({}),
            Some(OLD_AGENT),
            false,
            POLICY,
        ),
        ActivationTransition::RoleChangeRequiresRelaunch {
            current: Some(OLD_AGENT.into())
        }
    );
    assert_eq!(
        activation_receipt("role_change_requires_relaunch", Some(OLD_AGENT), AGENT),
        json!({
            "success": false,
            "error_code": "role_change_requires_relaunch",
            "error": "Agent 'synthetic-previous' cannot switch to 'synthetic-seat' without a relaunch"
        })
    );
    assert_eq!(
        activation_decision(
            &current,
            AGENT,
            PIN,
            ActivationPolicy {
                relaunch: true,
                ..POLICY
            },
        ),
        ActivationDecision::Apply
    );
}

#[test]
fn activation_superseded_when_agent_moved() {
    assert_eq!(
        transition(
            json!({"_agent_type": AGENT, "_agent_definition_hash": PIN}),
            json!({"_agent_definition_hash": PIN}),
            &[],
            json!({}),
            Some(OLD_AGENT),
            false,
            POLICY,
        ),
        ActivationTransition::Superseded {
            current: Some(AGENT.into())
        }
    );
    for current in [json!({}), json!({"_agent_type": null})] {
        assert_eq!(
            transition(
                current,
                json!({"_agent_definition_hash": PIN}),
                &[],
                json!({}),
                Some(OLD_AGENT),
                false,
                POLICY,
            ),
            ActivationTransition::Superseded { current: None }
        );
    }
    assert_eq!(
        activation_receipt("superseded", None, AGENT),
        json!({
            "success": false,
            "error_code": "activation_superseded",
            "error": "Activation superseded by agent 'None'"
        })
    );
}

#[test]
fn activation_supersedes_malformed_stored_agent() {
    for stored in [json!(7), json!(false)] {
        assert_eq!(
            transition(
                json!({
                    "_agent_type": stored,
                    "_agent_definition_keys": ["withdrawn"],
                    "withdrawn": "old"
                }),
                json!({
                    "_agent_type": AGENT,
                    "_agent_definition_hash": PIN,
                    "_agent_definition_keys": []
                }),
                &[],
                json!({}),
                None,
                false,
                ActivationPolicy {
                    relaunch: true,
                    ..POLICY
                },
            ),
            ActivationTransition::Superseded { current: None }
        );
    }
}

#[test]
fn identity_change_withdraws_previous_definition_keys() {
    assert_eq!(
        transition(
            json!({
                "_agent_type": OLD_AGENT,
                "_agent_definition_keys": ["shared", "withdrawn"],
                "_agent_definition_explicit_keys": ["withdrawn"],
                "_agent_definition_drift": "previous drift",
                "runtime_value": "live runtime value",
                "runtime_null": null,
                "shared": "old shared value",
                "step_workflow_complete": true
            }),
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": ["shared", "new_key"],
                "_agent_definition_explicit_keys": ["new_key"],
                "runtime_value": "unused fallback",
                "runtime_null": "unused fallback",
                "new_key": 1,
                "shared": "new shared value",
                "step_workflow_complete": false
            }),
            &["new_key", "shared"],
            json!({"new_key": 2}),
            Some(OLD_AGENT),
            false,
            ActivationPolicy {
                relaunch: true,
                ..POLICY
            },
        ),
        applied(
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": ["new_key", "shared"],
                "_agent_definition_explicit_keys": ["new_key"],
                "_agent_definition_drift": null,
                "withdrawn": null,
                "new_key": 2,
                "shared": "new shared value",
                "step_workflow_complete": false
            }),
            true,
        )
    );
}

#[test]
fn same_agent_refresh_unions_definition_keys() {
    for (current_agent, spawned) in [(AGENT, false), (OLD_AGENT, true)] {
        assert_eq!(
            transition(
                json!({
                    "_agent_type": current_agent,
                    "_agent_definition_keys": ["previous", "shared"],
                    "_agent_definition_explicit_keys": ["previous"],
                    "runtime_value": "keep",
                    "shared": "existing"
                }),
                json!({
                    "_agent_type": AGENT,
                    "_agent_definition_hash": PIN,
                    "_agent_definition_keys": ["shared", "new_key"],
                    "_agent_definition_explicit_keys": ["new_key"],
                    "runtime_value": "unused fallback",
                    "runtime_absent": "fallback",
                    "shared": "definition",
                    "new_key": true
                }),
                &["shared", "new_key"],
                json!({"shared": "overlay"}),
                Some(current_agent),
                spawned,
                ActivationPolicy {
                    relaunch: spawned,
                    ..POLICY
                },
            ),
            applied(
                json!({
                    "_agent_type": AGENT,
                    "_agent_definition_hash": PIN,
                    "_agent_definition_keys": ["new_key", "previous", "shared"],
                    "_agent_definition_explicit_keys": ["new_key", "previous"],
                    "shared": "overlay",
                    "runtime_absent": "fallback",
                    "new_key": true
                }),
                false,
            )
        );
    }
}

#[test]
fn refresh_keeps_live_persona_skills() {
    let current = json!({
        "_agent_type": AGENT,
        "_persona_name": "synthetic-persona",
        "_active_skill_names": ["synthetic-persona-skill"],
        "_skill_format": "synthetic-persona-format"
    });
    let changes = json!({
        "_agent_type": AGENT,
        "_agent_definition_hash": PIN,
        "_agent_definition_keys": [],
        "_agent_definition_explicit_keys": [],
        "_active_skill_names": ["synthetic-seat-skill"],
        "_skill_format": "synthetic-seat-format"
    });
    assert_eq!(
        transition(
            current.clone(),
            changes.clone(),
            &[],
            json!({}),
            Some(AGENT),
            false,
            POLICY
        ),
        applied(
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": [],
                "_agent_definition_explicit_keys": []
            }),
            false,
        )
    );
    assert_eq!(
        transition(
            current,
            changes,
            &[],
            json!({"_persona_name": null}),
            Some(AGENT),
            false,
            POLICY
        ),
        applied(
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": [],
                "_agent_definition_explicit_keys": [],
                "_persona_name": null,
                "_active_skill_names": ["synthetic-seat-skill"],
                "_skill_format": "synthetic-seat-format"
            }),
            false,
        )
    );
}

#[test]
fn changed_pin_reports_drift_and_reinjects() {
    const DRIFT: &str = "Definition `synthetic-seat` changed since this session activated it (`0123456789ab` → `fedcba987654`); the current definition now applies.";
    let current = json!({"_agent_type": AGENT, "_agent_definition_hash": OLD_PIN});
    assert_eq!(
        definition_drift_line(&vars(current.clone()), AGENT, PIN).as_deref(),
        Some(DRIFT)
    );
    assert_eq!(
        transition(
            current,
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": [],
                "_agent_definition_explicit_keys": []
            }),
            &[],
            json!({}),
            Some(AGENT),
            false,
            POLICY,
        ),
        applied(
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": [],
                "_agent_definition_explicit_keys": [],
                "_agent_definition_drift": DRIFT,
                "_agent_identity_reinject": true
            }),
            false,
        )
    );
}

#[test]
fn caller_variable_collisions_are_sorted_and_refused() {
    let caller = vars(json!({"zebra": 1, "middle": 2, "alpha": 3, "allowed": 4}));
    let changes = vars(json!({"zebra": 0}));
    let extra = vars(json!({"middle": 0, "zebra": 0}));
    let reserved = |key: &str| key == "alpha";
    assert_eq!(
        colliding_variable_error(Some(&caller), &changes, &extra, reserved).as_deref(),
        Some(
            "Caller variables collide with reserved or definition-owned keys: alpha, middle, zebra"
        )
    );
    assert_eq!(
        colliding_variable_error(None, &changes, &extra, reserved),
        None
    );
    assert_eq!(
        colliding_variable_error(
            Some(&vars(json!({"allowed": 4}))),
            &changes,
            &extra,
            reserved
        ),
        None
    );
}

#[test]
fn persona_changes_only_prompt_and_skills() {
    let skills = BTreeSet::from([
        "synthetic-zebra-skill".into(),
        "synthetic-alpha-skill".into(),
    ]);
    assert_eq!(
        persona_changes("synthetic-persona", Some(&skills), Some("synthetic-format")),
        vars(json!({
            "_persona_name": "synthetic-persona",
            "_active_skill_names": ["synthetic-alpha-skill", "synthetic-zebra-skill"],
            "_skill_format": "synthetic-format",
            "_agent_context_injected": false,
            "_agent_identity_reinject": true
        }))
    );
    assert_eq!(
        persona_changes("synthetic-persona", None, None),
        vars(json!({
            "_persona_name": "synthetic-persona",
            "_active_skill_names": null,
            "_skill_format": null,
            "_agent_context_injected": false,
            "_agent_identity_reinject": true
        }))
    );
}

#[test]
fn first_activation_over_configured_base_is_allowed() {
    assert_eq!(
        activation_decision(
            &vars(json!({"_agent_type": OLD_AGENT})),
            AGENT,
            PIN,
            ActivationPolicy {
                configured_base: Some(OLD_AGENT),
                ..POLICY
            },
        ),
        ActivationDecision::Apply
    );
    for current in [
        json!({}),
        json!({"_agent_type": null}),
        json!({"_agent_type": ""}),
        json!({"_agent_type": "default"}),
    ] {
        assert_eq!(
            activation_decision(&vars(current), AGENT, PIN, POLICY),
            ActivationDecision::Apply
        );
    }
}

#[test]
fn no_drift_for_first_activation_or_same_pin() {
    for current in [
        json!({}),
        json!({"_agent_type": AGENT, "_agent_definition_hash": null}),
        json!({"_agent_type": AGENT, "_agent_definition_hash": PIN}),
        json!({"_agent_type": OLD_AGENT, "_agent_definition_hash": OLD_PIN}),
    ] {
        assert_eq!(definition_drift_line(&vars(current), AGENT, PIN), None);
    }
}

#[test]
fn drift_pins_use_at_most_twelve_characters() {
    let existing = vars(json!({"_agent_type": AGENT, "_agent_definition_hash": "short"}));
    assert_eq!(
        definition_drift_line(&existing, AGENT, "αβγδεζηθικλμνξ").as_deref(),
        Some(
            "Definition `synthetic-seat` changed since this session activated it (`short` → `αβγδεζηθικλμ`); the current definition now applies."
        )
    );
}

#[test]
fn empty_or_null_personas_do_not_protect_skills() {
    for persona in [json!(""), Value::Null] {
        let outcome = transition(
            json!({"_agent_type": AGENT, "_persona_name": persona, "_active_skill_names": ["old"]}),
            json!({"_agent_type": AGENT, "_active_skill_names": ["new"]}),
            &[],
            json!({}),
            Some(AGENT),
            false,
            POLICY,
        );
        assert_eq!(
            outcome,
            applied(
                json!({
                    "_agent_type": AGENT,
                    "_active_skill_names": ["new"],
                    "_agent_definition_keys": [],
                    "_agent_definition_explicit_keys": []
                }),
                false
            )
        );
    }
}

#[test]
fn identity_change_does_not_invent_step_completion() {
    let outcome = transition(
        json!({"_agent_type": OLD_AGENT, "step_workflow_complete": true}),
        json!({"_agent_type": AGENT}),
        &[],
        json!({}),
        Some(OLD_AGENT),
        false,
        ActivationPolicy {
            relaunch: true,
            ..POLICY
        },
    );
    assert_eq!(
        outcome,
        applied(
            json!({
                "_agent_type": AGENT,
                "_agent_definition_keys": [],
                "_agent_definition_drift": null
            }),
            true
        )
    );
}

#[test]
fn superseded_receipt_names_the_current_agent() {
    assert_eq!(
        activation_receipt("superseded", Some(OLD_AGENT), AGENT),
        json!({
            "success": false,
            "error_code": "activation_superseded",
            "error": "Activation superseded by agent 'synthetic-previous'"
        })
    );
}

#[test]
fn persona_retains_empty_skill_set_distinct_from_none() {
    let skills = BTreeSet::new();
    assert_eq!(
        persona_changes("synthetic-persona", Some(&skills), None)["_active_skill_names"],
        json!([])
    );
    assert_eq!(
        persona_changes("synthetic-persona", None, None)["_active_skill_names"],
        Value::Null
    );
}

#[test]
fn always_reapply_keys_replace_existing_values() {
    let outcome = transition(
        json!({
            "_agent_type": AGENT,
            "_active_rule_names": ["synthetic-old-rule"],
            "_agent_blocked_tools": ["synthetic-old-tool"]
        }),
        json!({
            "_agent_type": AGENT,
            "_active_rule_names": ["synthetic-new-rule"],
            "_agent_blocked_tools": []
        }),
        &[],
        json!({}),
        Some(AGENT),
        false,
        POLICY,
    );
    assert_eq!(
        outcome,
        applied(
            json!({
                "_agent_type": AGENT,
                "_active_rule_names": ["synthetic-new-rule"],
                "_agent_blocked_tools": [],
                "_agent_definition_keys": [],
                "_agent_definition_explicit_keys": []
            }),
            false
        )
    );
}

#[test]
fn computed_drift_overrides_overlays_only_when_present() {
    for (pin, expected_drift, reinject) in [
        (
            OLD_PIN,
            "Definition `synthetic-seat` changed since this session activated it (`0123456789ab` → `fedcba987654`); the current definition now applies.",
            true,
        ),
        (PIN, "synthetic overlay", false),
    ] {
        let outcome = transition(
            json!({"_agent_type": AGENT, "_agent_definition_hash": pin}),
            json!({"_agent_type": AGENT, "_agent_definition_hash": PIN}),
            &[],
            json!({"_agent_definition_drift": "synthetic overlay", "_agent_identity_reinject": false}),
            Some(AGENT),
            false,
            ActivationPolicy {
                same_pin_noop: false,
                ..POLICY
            },
        );
        assert_eq!(
            outcome,
            applied(
                json!({
                    "_agent_type": AGENT,
                    "_agent_definition_hash": PIN,
                    "_agent_definition_keys": [],
                    "_agent_definition_explicit_keys": [],
                    "_agent_definition_drift": expected_drift,
                    "_agent_identity_reinject": reinject
                }),
                false
            )
        );
    }
}
