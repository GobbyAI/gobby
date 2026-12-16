//! Dormant spawn compatibility decisions from provider inventory facts.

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
    _provider: &'a str,
    _model: Option<&'a str>,
    _initial: ModelCapabilityFacts<'a>,
    _refreshed: Option<ModelCapabilityFacts<'a>>,
) -> Result<(), SpawnModelIncompatibility<'a>> {
    Ok(())
}
