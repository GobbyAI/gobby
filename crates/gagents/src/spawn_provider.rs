//! Dormant provider selection from resolved spawn inputs.

#[derive(Debug, Default)]
pub struct SpawnProviderInput<'a> {
    pub explicit_provider: Option<&'a str>,
    pub model: Option<&'a str>,
    /// Provider from the definition after applying project model defaults.
    pub agent_provider: Option<&'a str>,
    pub caller_source: Option<&'a str>,
    pub parent_source: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SpawnProviderError<'a> {
    ProviderRequiredForModel { model: &'a str },
    ProviderUnresolved,
}

/// Choose a provider before checking the selected provider and model against inventory.
pub fn resolve_spawn_provider(
    input: SpawnProviderInput<'_>,
) -> Result<String, SpawnProviderError<'_>> {
    if let Some(provider) = concrete_provider(input.explicit_provider) {
        return Ok(provider);
    }
    if let Some(model) = normalize_optional_model(input.model) {
        return Err(SpawnProviderError::ProviderRequiredForModel { model });
    }
    if let Some(provider) = concrete_provider(input.agent_provider) {
        return Ok(provider);
    }

    // A concrete caller source takes precedence even when it cannot launch a CLI.
    // The reporting parent is consulted only when the caller has no provider identity.
    [input.caller_source, input.parent_source]
        .into_iter()
        .filter_map(concrete_provider)
        .find(|source| source != "pipeline")
        .filter(|source| {
            matches!(
                source.as_str(),
                "agy" | "claude" | "codex" | "droid" | "grok"
            )
        })
        .ok_or(SpawnProviderError::ProviderUnresolved)
}

pub(crate) fn normalize_optional_model(model: Option<&str>) -> Option<&str> {
    model.map(str::trim).filter(|model| {
        !(model.is_empty()
            || model.eq_ignore_ascii_case("inherit")
            || model.starts_with('<') && model.ends_with('>'))
    })
}

fn concrete_provider(value: Option<&str>) -> Option<String> {
    let provider = value?.trim().to_lowercase();
    match provider.as_str() {
        "" | "inherit" => None,
        "anthropic" => Some("claude".into()),
        "openai" => Some("codex".into()),
        "xai" | "x.ai" => Some("grok".into()),
        _ => Some(provider),
    }
}
