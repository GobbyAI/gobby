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

/// Apply launch defaults before resolving reasoning against provider capabilities.
pub fn launch_reasoning_request<'a>(
    source: &LaunchModelSource,
    requested: LaunchReasoning<'a>,
    policy_effort: Option<&'a str>,
    definition: LaunchReasoning<'a>,
) -> LaunchReasoning<'a> {
    let policy = match source {
        LaunchModelSource::Policy => policy_effort,
        LaunchModelSource::Explicit | LaunchModelSource::Definition => None,
    };
    let effort = [requested.effort, policy, definition.effort]
        .into_iter()
        .flatten()
        .find(|effort| !effort.is_empty())
        .unwrap_or("medium");

    LaunchReasoning {
        effort: Some(effort),
        required: requested.required.or(definition.required),
    }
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

/// Build the ordered chain after resolving the primary model's reasoning request.
pub fn build_launch_model_chain(
    input: LaunchChainInput<'_>,
) -> Result<Vec<LaunchChainChoice<'_>>, LaunchChainError<'_>> {
    if input.reasoning_required && input.effective_effort.is_none() {
        return Err(LaunchChainError::RequiredReasoningUnavailable);
    }
    let fallbacks = match input.primary.source {
        LaunchModelSource::Explicit => &[],
        LaunchModelSource::Policy => input.policy_fallbacks,
        LaunchModelSource::Definition => input.definition_fallbacks,
    };

    let mut chain = Vec::with_capacity(fallbacks.len() + 1);
    chain.push(LaunchChainChoice {
        provider: input.provider,
        model: input.primary.model,
        effort: input.requested_effort,
    });
    for fallback in fallbacks {
        if is_denylisted(fallback.model, input.denylist) {
            return Err(LaunchChainError::FallbackModelDenied {
                model: fallback.model,
            });
        }
        chain.push(LaunchChainChoice {
            provider: fallback.provider,
            model: fallback.model,
            effort: fallback
                .effort
                .filter(|effort| !effort.is_empty())
                .unwrap_or(input.requested_effort),
        });
    }
    Ok(chain)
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
