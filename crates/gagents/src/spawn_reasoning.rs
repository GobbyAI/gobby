//! Dormant spawn reasoning resolution from supplied capability facts.

use std::borrow::Cow;

use gobby_core::admission::py_strip;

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

impl SpawnReasoningStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::Applied => "applied",
            Self::Unverified => "unverified",
            Self::UnsupportedProvider => "unsupported_provider",
            Self::UnsupportedModel => "unsupported_model",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SpawnReasoningResolution {
    pub requested_effort: Option<String>,
    pub effective_effort: Option<String>,
    pub reasoning_required: bool,
    pub status: SpawnReasoningStatus,
    pub message: Option<String>,
}

pub fn resolve_spawn_reasoning(input: SpawnReasoningInput<'_>) -> SpawnReasoningResolution {
    let Some(requested) = normalize_effort(input.requested_effort) else {
        return SpawnReasoningResolution {
            requested_effort: None,
            effective_effort: None,
            reasoning_required: false,
            status: SpawnReasoningStatus::NotRequested,
            message: None,
        };
    };
    let effort = if input.provider == "codex" && requested == "auto" {
        normalize_effort(input.catalog_default_effort)
            .filter(|default| default != "auto")
            .map_or(Cow::Borrowed("medium"), Cow::Owned)
    } else {
        Cow::Borrowed(requested.as_str())
    };

    let (status, effective_effort, message) = if effort == "auto" {
        (SpawnReasoningStatus::Applied, None, None)
    } else if !input.transport_supports_effort {
        (
            SpawnReasoningStatus::UnsupportedProvider,
            None,
            Some(format!(
                "Requested reasoning '{requested}' was not applied because spawned-terminal reasoning is not wired for provider '{}'.",
                input.provider
            )),
        )
    } else {
        match resolve_model_effort(&input, &effort) {
            Ok(status) => (status, Some(effort.into_owned()), None),
            Err(reason) => {
                let model = input
                    .model
                    .filter(|model| !model.is_empty())
                    .map_or_else(String::new, |model| format!(" model '{model}'"));
                (
                    SpawnReasoningStatus::UnsupportedModel,
                    None,
                    Some(format!(
                        "Requested reasoning '{requested}' is not supported for {}{model}: {reason}.",
                        input.provider
                    )),
                )
            }
        }
    };
    SpawnReasoningResolution {
        requested_effort: Some(requested),
        effective_effort,
        reasoning_required: input.reasoning_required,
        status,
        message,
    }
}

fn normalize_effort(value: Option<&str>) -> Option<String> {
    value
        .map(py_strip)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase)
}

fn resolve_model_effort(
    input: &SpawnReasoningInput<'_>,
    effort: &str,
) -> Result<SpawnReasoningStatus, Cow<'static, str>> {
    match input.catalog {
        CatalogReasoning::Unsupported => {
            return Err("model does not support reasoning effort".into());
        }
        CatalogReasoning::SupportedEfforts(efforts) => return verify_effort(effort, Some(efforts)),
        CatalogReasoning::Unknown => {}
    }

    match input.metadata {
        MetadataReasoning::Unknown => Ok(SpawnReasoningStatus::Unverified),
        MetadataReasoning::Unsupported => Err("model does not support reasoning effort".into()),
        MetadataReasoning::Supported {
            mandatory: true, ..
        } if effort == "none" => Err("model requires reasoning".into()),
        MetadataReasoning::Supported { efforts, .. } => verify_effort(effort, efforts),
    }
}

fn verify_effort(
    effort: &str,
    supported: Option<&[&str]>,
) -> Result<SpawnReasoningStatus, Cow<'static, str>> {
    if supported.is_some_and(|supported| !supported.contains(&effort)) {
        return Err(format!("unsupported reasoning effort: {effort}").into());
    }
    Ok(SpawnReasoningStatus::Applied)
}
