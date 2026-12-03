//! Shell-command classification for validation crediting.
//!
//! Signature-level stub; the classifier lands with its green commit.

pub mod shlex;

use serde::{Deserialize, Serialize};

/// How a wrapper rule exposes the command it runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WrapperKind {
    /// The inner command follows the prefix words and the wrapper's options.
    #[default]
    Prefix,
    /// The inner command follows the delimiter word.
    Delimiter,
    /// The single word after the prefix is a shell command string.
    CommandString,
}

/// One command wrapper that exposes an inner validation command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationCommandWrapper {
    /// Stable wrapper id, recorded in a match's wrapper chain.
    pub id: String,
    /// Human-readable wrapper label.
    pub label: String,
    /// Command prefixes the wrapper answers to.
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// How the inner command is found.
    #[serde(default)]
    pub kind: WrapperKind,
    /// The word that ends a delimiter wrapper's own arguments.
    #[serde(default = "default_delimiter")]
    pub delimiter: String,
    /// Wrapper options that consume the word after them.
    #[serde(default)]
    pub strip_options_with_values: Vec<String>,
}

fn default_delimiter() -> String {
    "--".to_owned()
}

/// One validation command matcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationCommandMatcher {
    /// Stable matcher id.
    pub id: String,
    /// Human-readable matcher label.
    pub label: String,
    /// Whether the matcher takes part in classification.
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    /// Languages the command validates.
    #[serde(default)]
    pub languages: Vec<String>,
    /// The command reads only `languages` code plus data and unindexed files.
    #[serde(default)]
    pub bounded_inputs: bool,
    /// Validation categories the command proves.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Command prefixes the matcher answers to.
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// Arguments that must all be present.
    #[serde(default)]
    pub required_args_all: Vec<String>,
    /// Arguments of which one must be present.
    #[serde(default)]
    pub required_args_any: Vec<String>,
    /// Arguments that refuse the match.
    #[serde(default)]
    pub forbidden_args_any: Vec<String>,
    /// Arguments that make the command run no validation.
    #[serde(default)]
    pub non_executing_args_any: Vec<String>,
    /// Arguments that make the evidence need execution confirmation.
    #[serde(default)]
    pub evidence_weakening_args_any: Vec<String>,
    /// Prefixes after which a bare argument weakens the evidence.
    #[serde(default)]
    pub evidence_weakening_bare_args_after: Vec<String>,
}

fn enabled_default() -> bool {
    true
}

/// Configuration for validation command recognition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationDetectionConfig {
    /// Whether classification runs at all.
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    /// Whether the built-in matchers take part.
    #[serde(default = "enabled_default")]
    pub builtin_matchers_enabled: bool,
    /// Built-in matcher ids left out.
    #[serde(default)]
    pub disabled_builtin_matcher_ids: Vec<String>,
    /// Extra prefix wrappers, given as command words.
    #[serde(default)]
    pub recognized_wrappers: Vec<String>,
    /// Extra wrapper rules, applied after the default rules.
    #[serde(default)]
    pub wrapper_rules: Vec<ValidationCommandWrapper>,
    /// Matchers applied after the built-ins.
    #[serde(default)]
    pub custom_matchers: Vec<ValidationCommandMatcher>,
}

/// The match metadata for one validation segment of a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationCommandMatch {
    /// The matching matcher's id.
    pub matcher_id: String,
    /// The matching matcher's label.
    pub label: String,
    /// The matcher's categories.
    pub categories: Vec<String>,
    /// The matcher's languages.
    pub languages: Vec<String>,
    /// The command as classified.
    pub command: String,
    /// The normalized argv, shell-joined.
    pub normalized_command: String,
    /// The segment's argv after wrapper and environment unwrapping.
    pub normalized_argv: Vec<String>,
    /// The ids of the wrappers unwrapped, outermost first.
    pub wrapper_chain: Vec<String>,
    /// The segment's position, counting nested command-string segments.
    pub segment_index: usize,
    /// The number of segments, counting nested command-string operators.
    pub segment_count: usize,
    /// The command's operators, then the nested command strings' operators.
    pub shell_operators: Vec<String>,
    /// Whether the arguments narrow the run so its evidence needs confirmation.
    pub evidence_requires_confirmation: bool,
    /// The matcher's bounded-inputs flag.
    pub bounded_inputs: bool,
}

/// Return the match for the first validation segment of `command`, if any.
///
/// `None` for `config` means the default configuration.
pub fn classify_validation_command(
    _command: &str,
    _config: Option<&ValidationDetectionConfig>,
) -> Option<ValidationCommandMatch> {
    None
}

/// Return one match per validation segment of a possibly compound `command`.
///
/// `None` for `config` means the default configuration.
pub fn classify_validation_segments(
    _command: &str,
    _config: Option<&ValidationDetectionConfig>,
) -> Vec<ValidationCommandMatch> {
    Vec::new()
}

/// Unwrap the exit-preserving `env` options and assignments before a command.
///
/// The last `-C` directory is pushed to `directories` when the unwrap succeeds.
pub fn unwrap_env_tokens(
    _tokens: &[String],
    _directories: Option<&mut Vec<String>>,
) -> Option<Vec<String>> {
    None
}

/// Unwrap the supported command-executing grammar of the validation launchers.
pub fn unwrap_validation_launcher_tokens(_tokens: &[String]) -> Option<Vec<String>> {
    None
}
