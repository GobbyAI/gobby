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
