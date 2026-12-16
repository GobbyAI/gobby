use gobby_agents::spawn_launch_model::{
    LaunchChainChoice, LaunchChainError, LaunchChainInput, LaunchFallback, LaunchModelChoice,
    LaunchModelSource, LaunchReasoning, build_launch_model_chain, launch_reasoning_request,
};

const POLICY: &[LaunchFallback<'_>] = &[
    LaunchFallback {
        provider: "droid",
        model: "policy-backup-a",
        effort: None,
    },
    LaunchFallback {
        provider: "claude",
        model: "policy-backup-b",
        effort: Some("low"),
    },
];
const DEFINITION: &[LaunchFallback<'_>] = &[LaunchFallback {
    provider: "grok",
    model: "definition-backup",
    effort: Some(""),
}];

fn chain_input(source: LaunchModelSource) -> LaunchChainInput<'static> {
    LaunchChainInput {
        provider: "codex",
        primary: LaunchModelChoice {
            model: "primary",
            source,
        },
        requested_effort: "auto",
        reasoning_required: false,
        effective_effort: None,
        policy_fallbacks: POLICY,
        definition_fallbacks: DEFINITION,
        denylist: &[],
    }
}

#[test]
fn requested_effort_and_required_flag_keep_explicit_precedence() {
    let requested = LaunchReasoning {
        effort: Some("auto"),
        required: Some(false),
    };
    assert_eq!(
        launch_reasoning_request(
            &LaunchModelSource::Policy,
            requested,
            Some("high"),
            LaunchReasoning {
                effort: Some("low"),
                required: Some(true)
            },
        ),
        requested,
    );
}

#[test]
fn reasoning_defaults_follow_selected_source_then_definition_then_medium() {
    for (source, policy_effort, agent_effort, expected) in [
        (LaunchModelSource::Policy, Some("high"), Some("low"), "high"),
        (LaunchModelSource::Policy, Some(""), Some("low"), "low"),
        (
            LaunchModelSource::Definition,
            Some("high"),
            Some("low"),
            "low",
        ),
        (
            LaunchModelSource::Explicit,
            Some("high"),
            Some("low"),
            "low",
        ),
        (LaunchModelSource::Definition, None, Some(""), "medium"),
    ] {
        let resolution = launch_reasoning_request(
            &source,
            LaunchReasoning {
                effort: Some(""),
                required: None,
            },
            policy_effort,
            LaunchReasoning {
                effort: agent_effort,
                required: Some(true),
            },
        );
        assert_eq!(
            resolution,
            LaunchReasoning {
                effort: Some(expected),
                required: Some(true)
            }
        );
    }
}

#[test]
fn policy_chain_keeps_declared_order_and_requested_effort() {
    let result = build_launch_model_chain(LaunchChainInput {
        effective_effort: Some("high"),
        ..chain_input(LaunchModelSource::Policy)
    });
    assert_eq!(
        result,
        Ok(vec![
            LaunchChainChoice {
                provider: "codex",
                model: "primary",
                effort: "auto"
            },
            LaunchChainChoice {
                provider: "droid",
                model: "policy-backup-a",
                effort: "auto"
            },
            LaunchChainChoice {
                provider: "claude",
                model: "policy-backup-b",
                effort: "low"
            },
        ])
    );
}

#[test]
fn definition_chain_uses_its_own_fallbacks_and_inherits_when_effort_is_blank() {
    let result = build_launch_model_chain(chain_input(LaunchModelSource::Definition));
    assert_eq!(
        result,
        Ok(vec![
            LaunchChainChoice {
                provider: "codex",
                model: "primary",
                effort: "auto"
            },
            LaunchChainChoice {
                provider: "grok",
                model: "definition-backup",
                effort: "auto"
            },
        ])
    );
}

#[test]
fn explicit_and_empty_policy_chains_have_no_fallbacks() {
    let explicit = LaunchChainInput {
        denylist: &["backup"],
        ..chain_input(LaunchModelSource::Explicit)
    };
    let empty_policy = LaunchChainInput {
        policy_fallbacks: &[],
        ..chain_input(LaunchModelSource::Policy)
    };
    for input in [explicit, empty_policy] {
        assert_eq!(
            build_launch_model_chain(input),
            Ok(vec![LaunchChainChoice {
                provider: "codex",
                model: "primary",
                effort: "auto"
            },])
        );
    }
}

#[test]
fn first_denied_fallback_refuses_the_chain() {
    let result = build_launch_model_chain(LaunchChainInput {
        denylist: &["BACKUP"],
        ..chain_input(LaunchModelSource::Policy)
    });
    assert_eq!(
        result,
        Err(LaunchChainError::FallbackModelDenied {
            model: "policy-backup-a"
        })
    );
}

#[test]
fn required_reasoning_failure_precedes_fallback_denial() {
    let result = build_launch_model_chain(LaunchChainInput {
        reasoning_required: true,
        denylist: &["backup"],
        ..chain_input(LaunchModelSource::Definition)
    });
    assert_eq!(result, Err(LaunchChainError::RequiredReasoningUnavailable));
}
