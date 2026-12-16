//! Dormant primary launch-model choice from resolved project and definition facts.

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

pub fn agent_provider_for_spawn<'a>(
    _agent: Option<LaunchModelAgent<'a>>,
    _explicit_model: Option<&str>,
) -> Option<&'a str> {
    None
}

pub fn select_launch_model(
    _input: LaunchModelInput<'_>,
) -> Result<LaunchModelChoice<'_>, LaunchModelError<'_>> {
    Err(LaunchModelError::ModelRequired)
}
