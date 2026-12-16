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

pub fn resolve_spawn_provider(
    _input: SpawnProviderInput<'_>,
) -> Result<String, SpawnProviderError<'_>> {
    Err(SpawnProviderError::ProviderUnresolved)
}
