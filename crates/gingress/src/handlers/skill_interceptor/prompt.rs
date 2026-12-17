//! Prompt-surface `/gobby` and `$gobby` commands: routing, bounded help and unknown names
//! (Python `_intercept_skill_command`, `_generate_help_content`, `_skill_not_found_context`).

use serde_json::{Map, Value};
use uuid::Uuid;

use super::{InstalledSkill, SkillInterceptionError, SkillMetadataSource};

/// The opening line of every help answer.
pub const HELP_DIRECTIVE: &str =
    "Display this help immediately and finish. Make zero tool calls.\n\n";

/// Renders a stored prompt template with the given variables, or `None` when no usable
/// template exists, which selects the built-in text.
pub type PromptTemplate<'a> = dyn Fn(&Map<String, Value>) -> Option<String> + 'a;

/// A recognised prompt command.
#[derive(Debug, PartialEq, Eq)]
pub struct PromptCommand {
    /// `$gobby` when the prompt starts with `$`, otherwise `/gobby`.
    pub prefix: &'static str,
    request: String,
    operator_commands: bool,
}

/// What a prompt command resolves to.
#[derive(Debug, PartialEq, Eq)]
pub enum PromptRoute {
    Help,
    Unknown(String),
    Context(String),
}

/// The command in an already trimmed prompt, if it is one.
pub fn prompt_command(_prompt: &str) -> Option<PromptCommand> {
    None
}

/// Route a command. Only a skill-name lookup reads `source`.
pub async fn route_prompt(
    _command: &PromptCommand,
    _catalog_json: Option<&str>,
    _source: Option<&dyn SkillMetadataSource>,
    _project: Option<Uuid>,
) -> Result<PromptRoute, SkillInterceptionError> {
    Ok(PromptRoute::Help)
}

/// The capability and standalone-skill lists at one description limit.
pub fn help_lists(
    _catalog_json: Option<&str>,
    _skills: &[InstalledSkill],
    _prefix: &str,
    _limit: usize,
) -> Result<(String, String), SkillInterceptionError> {
    Ok((String::new(), String::new()))
}

/// The first help text within `ceiling` bytes at description limits 120, 60 and 0, or the
/// over-limit text.
pub fn help_content(
    _catalog_json: Option<&str>,
    _skills: &[InstalledSkill],
    _prefix: &str,
    _ceiling: usize,
    _template: &PromptTemplate<'_>,
) -> Result<String, SkillInterceptionError> {
    Ok(String::new())
}

/// Help when a read failed.
pub fn help_unavailable() -> String {
    String::new()
}

/// Up to five suggested names for an unknown one.
pub fn close_matches(_skills: &[InstalledSkill], _name: &str) -> Vec<String> {
    Vec::new()
}

/// The not-found text, without the help that follows it.
pub fn not_found_content(
    _name: &str,
    _close: &[String],
    _prefix: &str,
    _template: &PromptTemplate<'_>,
) -> String {
    String::new()
}

#[cfg(test)]
mod tests;
