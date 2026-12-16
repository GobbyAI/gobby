use gobby_agents::spawn_provider::{
    SpawnProviderError, SpawnProviderInput, resolve_spawn_provider,
};

#[test]
fn explicit_provider_aliases_win_over_definition_and_sessions() {
    for (explicit, expected) in [
        (" AnThRoPiC ", "claude"),
        (" OpenAI ", "codex"),
        (" xAI ", "grok"),
        (" X.AI ", "grok"),
        ("future-provider", "future-provider"),
    ] {
        let provider = resolve_spawn_provider(SpawnProviderInput {
            explicit_provider: Some(explicit),
            model: Some("other-provider/opaque-selector"),
            agent_provider: Some("agy"),
            caller_source: Some("droid"),
            parent_source: Some("claude"),
        });
        assert_eq!(provider.as_deref(), Ok(expected), "provider {explicit:?}");
    }
}

#[test]
fn model_requires_an_explicit_provider() {
    for explicit_provider in [None, Some("  "), Some(" InHeRiT ")] {
        let provider = resolve_spawn_provider(SpawnProviderInput {
            explicit_provider,
            model: Some("  other-provider/opaque-selector  "),
            agent_provider: Some("claude"),
            caller_source: Some("codex"),
            ..Default::default()
        });
        assert_eq!(
            provider,
            Err(SpawnProviderError::ProviderRequiredForModel {
                model: "other-provider/opaque-selector",
            })
        );
    }
}

#[test]
fn absent_models_allow_definition_provider_to_win() {
    for model in [None, Some("  "), Some(" InHeRiT "), Some("<unknown>")] {
        let provider = resolve_spawn_provider(SpawnProviderInput {
            explicit_provider: Some("inherit"),
            model,
            agent_provider: Some(" x.ai "),
            caller_source: Some("codex"),
            parent_source: Some("claude"),
        });
        assert_eq!(provider.as_deref(), Ok("grok"), "model {model:?}");
    }
}

#[test]
fn spawning_session_precedes_reporting_parent() {
    let provider = resolve_spawn_provider(SpawnProviderInput {
        agent_provider: Some("inherit"),
        caller_source: Some(" OPENAI "),
        parent_source: Some("droid"),
        ..Default::default()
    });
    assert_eq!(provider.as_deref(), Ok("codex"));
}

#[test]
fn missing_or_pipeline_caller_allows_parent_source() {
    for caller_source in [None, Some(" "), Some(" inherit "), Some(" Pipeline ")] {
        let provider = resolve_spawn_provider(SpawnProviderInput {
            caller_source,
            parent_source: Some(" droid "),
            ..Default::default()
        });
        assert_eq!(provider.as_deref(), Ok("droid"), "caller {caller_source:?}");
    }
}

#[test]
fn default_source_must_be_spawn_capable() {
    for (caller_source, parent_source) in [
        (None, None),
        (None, Some("pipeline")),
        (Some("external"), Some("codex")),
        (Some("pipeline"), Some("external")),
    ] {
        let provider = resolve_spawn_provider(SpawnProviderInput {
            caller_source,
            parent_source,
            ..Default::default()
        });
        assert_eq!(provider, Err(SpawnProviderError::ProviderUnresolved));
    }
}
