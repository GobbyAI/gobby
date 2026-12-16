//! Dormant spawn reasoning resolution from supplied capability facts.

#[derive(Clone, Copy, Debug, Default)]
pub enum CatalogReasoning<'a> {
    #[default]
    Unknown,
    Unsupported,
    SupportedEfforts(&'a [&'a str]),
}

#[derive(Clone, Copy, Debug, Default)]
pub enum MetadataReasoning<'a> {
    #[default]
    Unknown,
    Unsupported,
    Supported {
        mandatory: bool,
        efforts: Option<&'a [&'a str]>,
    },
}

#[derive(Debug, Default)]
pub struct SpawnReasoningInput<'a> {
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub requested_effort: Option<&'a str>,
    pub reasoning_required: bool,
    pub transport_supports_effort: bool,
    pub catalog_default_effort: Option<&'a str>,
    pub catalog: CatalogReasoning<'a>,
    pub metadata: MetadataReasoning<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SpawnReasoningStatus {
    NotRequested,
    Applied,
    Unverified,
    UnsupportedProvider,
    UnsupportedModel,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SpawnReasoningResolution {
    pub requested_effort: Option<String>,
    pub effective_effort: Option<String>,
    pub reasoning_required: bool,
    pub status: SpawnReasoningStatus,
    pub message: Option<String>,
}

pub fn resolve_spawn_reasoning(_input: SpawnReasoningInput<'_>) -> SpawnReasoningResolution {
    SpawnReasoningResolution {
        requested_effort: None,
        effective_effort: None,
        reasoning_required: false,
        status: SpawnReasoningStatus::NotRequested,
        message: None,
    }
}
