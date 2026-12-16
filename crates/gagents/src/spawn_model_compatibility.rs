//! Dormant spawn compatibility decisions from provider inventory facts.

use crate::spawn_provider::normalize_optional_model;

#[derive(Clone, Copy, Debug)]
pub enum TargetCatalogMatch {
    Served,
    AuthoritativeMiss,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct ModelCapabilityFacts<'a> {
    pub target: TargetCatalogMatch,
    /// Spawn-capable providers whose inventory serves the requested model.
    pub serving_providers: &'a [&'a str],
}

#[derive(Debug, PartialEq, Eq)]
pub struct SpawnModelIncompatibility<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub compatible_providers: Vec<&'a str>,
}

/// `refreshed` is the result of at most one successful collection with usable facts.
/// An unavailable or unsuccessful collection is represented by `None`.
pub fn check_spawn_model_compatibility<'a>(
    provider: &'a str,
    model: Option<&'a str>,
    initial: ModelCapabilityFacts<'a>,
    refreshed: Option<ModelCapabilityFacts<'a>>,
) -> Result<(), SpawnModelIncompatibility<'a>> {
    let Some(model) = normalize_optional_model(model) else {
        return Ok(());
    };
    if matches!(model, "local" | "endpoint") || model.starts_with("endpoint:") {
        return Ok(());
    }

    let Err(initial_refusal) = catalog_verdict(provider, model, initial) else {
        return Ok(());
    };
    let Some(facts) = refreshed else {
        return Err(initial_refusal);
    };
    match catalog_verdict(provider, model, facts) {
        Ok(())
            if matches!(initial.target, TargetCatalogMatch::AuthoritativeMiss)
                && matches!(facts.target, TargetCatalogMatch::Unknown) =>
        {
            // Losing access to the target catalog does not overturn its refusal.
            Err(initial_refusal)
        }
        verdict => verdict,
    }
}

fn catalog_verdict<'a>(
    provider: &'a str,
    model: &'a str,
    facts: ModelCapabilityFacts<'a>,
) -> Result<(), SpawnModelIncompatibility<'a>> {
    if matches!(facts.target, TargetCatalogMatch::Served) {
        return Ok(());
    }
    let mut compatible_providers = facts
        .serving_providers
        .iter()
        .copied()
        .filter(|&candidate| candidate != provider)
        .collect::<Vec<_>>();
    if compatible_providers.is_empty() && matches!(facts.target, TargetCatalogMatch::Unknown) {
        return Ok(());
    }
    compatible_providers.sort_unstable();
    compatible_providers.dedup();
    Err(SpawnModelIncompatibility {
        provider,
        model,
        compatible_providers,
    })
}
