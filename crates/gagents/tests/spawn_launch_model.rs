use gobby_agents::spawn_launch_model::{
    LaunchModelAgent, LaunchModelChoice, LaunchModelError, LaunchModelInput, LaunchModelPolicy,
    LaunchModelSource, agent_provider_for_spawn, select_launch_model,
};

const AGENT: LaunchModelAgent<'_> = LaunchModelAgent {
    name: "synthetic-role",
    provider: Some("claude"),
    model: Some("  definition-standard  "),
    policy: Some(LaunchModelPolicy {
        provider: "codex",
        model: "policy-standard",
    }),
};

#[test]
fn explicit_model_wins_and_is_exempt_from_default_denylist() {
    let result = select_launch_model(LaunchModelInput {
        provider: "codex",
        explicit_model: Some("  vendor/blocked-v2[1m]  "),
        agent: Some(AGENT),
        denylist: &["blocked"],
    });
    assert_eq!(
        result,
        Ok(LaunchModelChoice {
            model: "vendor/blocked-v2[1m]",
            source: LaunchModelSource::Explicit,
        })
    );
}

#[test]
fn policy_provider_applies_only_without_an_explicit_model() {
    for model in [None, Some("  "), Some(" Inherit "), Some("<unreported>")] {
        assert_eq!(agent_provider_for_spawn(Some(AGENT), model), Some("codex"));
    }
    assert_eq!(
        agent_provider_for_spawn(Some(AGENT), Some("explicit")),
        Some("claude")
    );
    assert_eq!(agent_provider_for_spawn(None, None), None);
}

#[test]
fn policy_model_applies_only_to_its_provider() {
    for (provider, model, source) in [
        ("codex", "policy-standard", LaunchModelSource::Policy),
        (
            "droid",
            "definition-standard",
            LaunchModelSource::Definition,
        ),
    ] {
        let result = select_launch_model(LaunchModelInput {
            provider,
            explicit_model: Some(" Inherit "),
            agent: Some(AGENT),
            denylist: &[],
        });
        assert_eq!(result, Ok(LaunchModelChoice { model, source }));
    }
}

#[test]
fn default_system_agent_needs_an_explicit_model_even_with_project_policy() {
    let result = select_launch_model(LaunchModelInput {
        provider: "codex",
        explicit_model: None,
        agent: Some(LaunchModelAgent {
            name: "default",
            ..AGENT
        }),
        denylist: &[],
    });
    assert_eq!(result, Err(LaunchModelError::UnpinnedDefaultAgent));
}

#[test]
fn denylist_rejects_policy_and_definition_name_tokens() {
    let model = "Vendor/one:_BLOCKED..v2[128k]";
    let agent = LaunchModelAgent {
        model: Some(model),
        policy: Some(LaunchModelPolicy {
            model,
            ..AGENT.policy.unwrap()
        }),
        ..AGENT
    };
    for provider in ["codex", "claude"] {
        let result = select_launch_model(LaunchModelInput {
            provider,
            explicit_model: None,
            agent: Some(agent),
            denylist: &["", "   ", " BlOcKeD "],
        });
        assert_eq!(result, Err(LaunchModelError::DefaultModelDenied { model }));
    }
}

#[test]
fn denylist_ignores_substrings_and_bracket_suffixes() {
    let model = "vendor/unblocked-v2[blocked]";
    let result = select_launch_model(LaunchModelInput {
        provider: "claude",
        explicit_model: None,
        agent: Some(LaunchModelAgent {
            model: Some(model),
            ..AGENT
        }),
        denylist: &["blocked"],
    });
    assert_eq!(
        result,
        Ok(LaunchModelChoice {
            model,
            source: LaunchModelSource::Definition,
        })
    );
}

#[test]
fn no_usable_model_refuses_before_launch() {
    let result = select_launch_model(LaunchModelInput {
        provider: "droid",
        explicit_model: Some("<unreported>"),
        agent: Some(LaunchModelAgent {
            model: Some("inherit"),
            ..AGENT
        }),
        denylist: &[],
    });
    assert_eq!(result, Err(LaunchModelError::ModelRequired));
}
