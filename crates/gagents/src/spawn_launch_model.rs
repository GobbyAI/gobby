//! Dormant primary launch-model choice from resolved project and definition facts.

use crate::spawn_provider::normalize_optional_model;

#[derive(Clone, Copy, Debug)]
pub struct LaunchModelAgent<'a> {
    pub name: &'a str,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    /// The already validated project policy entry for this definition.
    pub policy: Option<LaunchModelPolicy<'a>>,
}

#[derive(Clone, Copy, Debug)]
pub struct LaunchModelPolicy<'a> {
    pub provider: &'a str,
    pub model: &'a str,
}

#[derive(Debug)]
pub struct LaunchModelInput<'a> {
    pub provider: &'a str,
    pub explicit_model: Option<&'a str>,
    pub agent: Option<LaunchModelAgent<'a>>,
    pub denylist: &'a [&'a str],
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchModelSource {
    Explicit,
    Policy,
    Definition,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LaunchModelChoice<'a> {
    pub model: &'a str,
    pub source: LaunchModelSource,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchModelError<'a> {
    UnpinnedDefaultAgent,
    ModelRequired,
    DefaultModelDenied { model: &'a str },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchReasoning<'a> {
    pub effort: Option<&'a str>,
    pub required: Option<bool>,
}

pub fn launch_reasoning_request<'a>(
    _source: &LaunchModelSource,
    _requested: LaunchReasoning<'a>,
    _policy_effort: Option<&'a str>,
    _definition: LaunchReasoning<'a>,
) -> LaunchReasoning<'a> {
    LaunchReasoning::default()
}

#[derive(Clone, Copy, Debug)]
pub struct LaunchFallback<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub effort: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LaunchChainChoice<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
}

#[derive(Debug)]
pub struct LaunchChainInput<'a> {
    pub provider: &'a str,
    pub primary: LaunchModelChoice<'a>,
    pub requested_effort: &'a str,
    pub reasoning_required: bool,
    pub effective_effort: Option<&'a str>,
    pub policy_fallbacks: &'a [LaunchFallback<'a>],
    pub definition_fallbacks: &'a [LaunchFallback<'a>],
    pub denylist: &'a [&'a str],
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchChainError<'a> {
    RequiredReasoningUnavailable,
    FallbackModelDenied { model: &'a str },
}

pub fn build_launch_model_chain(
    _input: LaunchChainInput<'_>,
) -> Result<Vec<LaunchChainChoice<'_>>, LaunchChainError<'_>> {
    Err(LaunchChainError::RequiredReasoningUnavailable)
}

/// Resolve the definition's provider input before selecting the effective provider.
pub fn agent_provider_for_spawn<'a>(
    agent: Option<LaunchModelAgent<'a>>,
    explicit_model: Option<&str>,
) -> Option<&'a str> {
    let agent = agent?;
    if normalize_optional_model(explicit_model).is_none()
        && let Some(policy) = agent.policy
    {
        return Some(policy.provider);
    }
    agent.provider
}

/// Select the primary model before inventory and reasoning checks.
pub fn select_launch_model(
    input: LaunchModelInput<'_>,
) -> Result<LaunchModelChoice<'_>, LaunchModelError<'_>> {
    if let Some(model) = normalize_optional_model(input.explicit_model) {
        return Ok(LaunchModelChoice {
            model,
            source: LaunchModelSource::Explicit,
        });
    }

    let agent = input.agent.ok_or(LaunchModelError::ModelRequired)?;
    if agent.name == "default" {
        return Err(LaunchModelError::UnpinnedDefaultAgent);
    }

    let (model, source) = match agent
        .policy
        .filter(|policy| policy.provider == input.provider)
    {
        Some(policy) => (policy.model, LaunchModelSource::Policy),
        None => (
            normalize_optional_model(agent.model).ok_or(LaunchModelError::ModelRequired)?,
            LaunchModelSource::Definition,
        ),
    };
    if is_denylisted(model, input.denylist) {
        return Err(LaunchModelError::DefaultModelDenied { model });
    }
    Ok(LaunchModelChoice { model, source })
}

fn is_denylisted(model: &str, denylist: &[&str]) -> bool {
    let model = model.trim();
    let name = model
        .split_once('[')
        .map_or(model, |(name, _)| name)
        .to_lowercase();
    denylist.iter().any(|term| {
        let term = term.trim().to_lowercase();
        !term.is_empty()
            && name
                .split(['-', '.', '_', '/', ':'])
                .any(|token| token == term)
    })
}
