//! Shell-command classification for validation crediting, ported from
//! `gobby.config.validation_detection`.
//!
//! The public API of this module and of [`shlex`] is frozen for the rule chunks that
//! consume it. Answers equal Python's, except that a newline right after a redirection
//! keeps the next command (see the [`shlex`] module documentation), and for characters
//! whose Unicode category differs between the two Unicode databases.
//!
//! Deserializing a configuration trims and refuses what Python's models do: ids and labels
//! lose their surrounding whitespace and may not be empty, and a matcher with bounded
//! inputs names its languages.

mod matchers;
mod pystr;
pub mod shlex;

use std::cmp::Reverse;
use std::sync::OnceLock;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use matchers::{ArgumentGrammar, CommandGrammar, LAUNCHERS};
use shlex::{ParsedShellCommand, is_py_space, parse_shell_command, safe_split};

/// The wrapper nesting depth after which a segment is matched as it stands.
const MAX_WRAPPER_NORMALIZATION_DEPTH: usize = 8;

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
    #[serde(deserialize_with = "wrapper_id")]
    pub id: String,
    /// Human-readable wrapper label.
    #[serde(deserialize_with = "wrapper_label")]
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

fn wrapper_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    required(deserializer, "wrapper id is required")
}

fn wrapper_label<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    required(deserializer, "wrapper label is required")
}

fn matcher_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    required(deserializer, "matcher id is required")
}

fn matcher_label<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    required(deserializer, "matcher label is required")
}

/// Read a string, trimmed as `str.strip` trims it, refusing an empty one with `reason`.
fn required<'de, D: Deserializer<'de>>(deserializer: D, reason: &str) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    let value = value.trim_matches(is_py_space);
    if value.is_empty() {
        return Err(D::Error::custom(reason));
    }
    Ok(value.to_owned())
}

/// One validation command matcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationCommandMatcher {
    /// Stable matcher id.
    pub id: String,
    /// Human-readable matcher label.
    pub label: String,
    /// Whether the matcher takes part in classification.
    pub enabled: bool,
    /// Languages the command validates.
    pub languages: Vec<String>,
    /// The command reads only `languages` code plus data and unindexed files.
    pub bounded_inputs: bool,
    /// Validation categories the command proves.
    pub categories: Vec<String>,
    /// Command prefixes the matcher answers to.
    pub prefixes: Vec<String>,
    /// Arguments that must all be present.
    pub required_args_all: Vec<String>,
    /// Arguments of which one must be present.
    pub required_args_any: Vec<String>,
    /// Arguments that refuse the match.
    pub forbidden_args_any: Vec<String>,
    /// Arguments that make the command run no validation.
    pub non_executing_args_any: Vec<String>,
    /// Arguments that make the evidence need execution confirmation.
    pub evidence_weakening_args_any: Vec<String>,
    /// Prefixes after which a bare argument weakens the evidence.
    pub evidence_weakening_bare_args_after: Vec<String>,
}

/// The fields [`ValidationCommandMatcher`] is read from, before they are checked together.
#[derive(Deserialize)]
#[serde(
    remote = "ValidationCommandMatcher",
    rename = "ValidationCommandMatcher",
    deny_unknown_fields
)]
struct MatcherFields {
    #[serde(deserialize_with = "matcher_id")]
    id: String,
    #[serde(deserialize_with = "matcher_label")]
    label: String,
    #[serde(default = "enabled_default")]
    enabled: bool,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default)]
    bounded_inputs: bool,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    prefixes: Vec<String>,
    #[serde(default)]
    required_args_all: Vec<String>,
    #[serde(default)]
    required_args_any: Vec<String>,
    #[serde(default)]
    forbidden_args_any: Vec<String>,
    #[serde(default)]
    non_executing_args_any: Vec<String>,
    #[serde(default)]
    evidence_weakening_args_any: Vec<String>,
    #[serde(default)]
    evidence_weakening_bare_args_after: Vec<String>,
}

impl<'de> Deserialize<'de> for ValidationCommandMatcher {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let matcher = MatcherFields::deserialize(deserializer)?;
        if matcher.bounded_inputs && matcher.languages.is_empty() {
            return Err(D::Error::custom("bounded_inputs requires languages"));
        }
        Ok(matcher)
    }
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
    command: &str,
    config: Option<&ValidationDetectionConfig>,
) -> Option<ValidationCommandMatch> {
    validation_matches(command, config, true).into_iter().next()
}

/// Return one match per validation segment of a possibly compound `command`.
///
/// `None` for `config` means the default configuration.
pub fn classify_validation_segments(
    command: &str,
    config: Option<&ValidationDetectionConfig>,
) -> Vec<ValidationCommandMatch> {
    validation_matches(command, config, false)
}

/// Unwrap the exit-preserving `env` options and assignments before a command.
///
/// The last `-C` directory is pushed to `directories` when the unwrap succeeds.
pub fn unwrap_env_tokens(
    tokens: &[String],
    directories: Option<&mut Vec<String>>,
) -> Option<Vec<String>> {
    if !tokens
        .first()
        .is_some_and(|head| matches_command_token(head, "env"))
    {
        return None;
    }
    let mut cursor = 1;
    let mut directory: Option<&str> = None;
    let mut operand_boundary = false;
    while let Some(token) = tokens.get(cursor) {
        if token == "--" || token == "-" {
            cursor += 1;
            operand_boundary = true;
            break;
        }
        if token == "-i" || token == "--ignore-environment" {
            cursor += 1;
            continue;
        }
        let (option, attached) = match token.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (token.as_str(), None),
        };
        if matches!(option, "-u" | "--unset" | "-C" | "--chdir") {
            let value = match (attached, tokens.get(cursor + 1)) {
                (Some(value), _) if option.starts_with("--") => {
                    cursor += 1;
                    value
                }
                (None, Some(next)) => {
                    cursor += 2;
                    next.as_str()
                }
                _ => return None,
            };
            if value.is_empty() {
                return None;
            }
            if matches!(option, "-C" | "--chdir") {
                // env changes directory once, using the last -C.
                directory = Some(value);
            }
            continue;
        }
        if token.starts_with('-') {
            return None;
        }
        break;
    }
    while tokens
        .get(cursor)
        .is_some_and(|token| looks_like_env_assignment(token))
    {
        cursor += 1;
    }
    if !operand_boundary && tokens.get(cursor).is_some_and(|token| token == "--") {
        cursor += 1;
    }
    if tokens
        .get(cursor)
        .is_none_or(|token| token.starts_with('-'))
    {
        return None;
    }
    if let (Some(directories), Some(directory)) = (directories, directory) {
        directories.push(directory.to_owned());
    }
    Some(tokens[cursor..].to_vec())
}

/// Unwrap the supported command-executing grammar of the validation launchers.
pub fn unwrap_validation_launcher_tokens(tokens: &[String]) -> Option<Vec<String>> {
    let head = command_name(tokens.first()?);
    let launcher = LAUNCHERS.iter().find(|launcher| launcher.head == head)?;
    let mut index = 1;
    let mut waits_for_child = !launcher.waits_only_with_flag;
    while let Some(token) = tokens.get(index).filter(|token| token.starts_with('-')) {
        if token == "--" {
            index += 1;
            break;
        }
        if launcher.flags.contains(&token.as_str()) {
            if token == "-w" || token == "--wait" {
                waits_for_child = true;
            }
            index += 1;
            continue;
        }
        if !launcher.priority_options {
            return None;
        }
        let (option, value) = match token.split_once('=') {
            Some((option, value)) if is_priority_option(option) => (option, value),
            None if is_priority_option(token) => {
                index += 1;
                (token.as_str(), tokens.get(index)?.as_str())
            }
            _ => match (token.strip_prefix("-c"), token.strip_prefix("-n")) {
                (Some(value), _) if !value.is_empty() => ("-c", value),
                (_, Some(value)) if !value.is_empty() => ("-n", value),
                _ => return None,
            },
        };
        let allowed = if matches!(option, "-c" | "--class") {
            matches!(
                value,
                "0" | "1" | "2" | "3" | "none" | "realtime" | "best-effort" | "idle"
            )
        } else {
            matches!(value, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7")
        };
        if !allowed {
            return None;
        }
        index += 1;
    }
    let inner = tokens.get(index..).unwrap_or_default();
    (waits_for_child && !inner.is_empty()).then(|| inner.to_vec())
}

fn is_priority_option(option: &str) -> bool {
    matches!(option, "-c" | "--class" | "-n" | "--classdata")
}

/// One normalized segment: its argv, the wrappers unwrapped, nested operators.
struct NormalizedSegment {
    argv: Vec<String>,
    wrapper_chain: Vec<String>,
    shell_operators: Vec<String>,
}

/// A wrapper rule in force for one classification, with its command grammar.
type Rule<'a> = (&'a ValidationCommandWrapper, CommandGrammar);

fn default_config() -> &'static ValidationDetectionConfig {
    static CONFIG: OnceLock<ValidationDetectionConfig> = OnceLock::new();
    CONFIG.get_or_init(|| ValidationDetectionConfig {
        enabled: true,
        builtin_matchers_enabled: true,
        disabled_builtin_matcher_ids: Vec::new(),
        recognized_wrappers: matchers::DEFAULT_RECOGNIZED_WRAPPERS
            .iter()
            .map(|wrapper| (*wrapper).to_owned())
            .collect(),
        wrapper_rules: Vec::new(),
        custom_matchers: Vec::new(),
    })
}

fn validation_matches(
    command: &str,
    config: Option<&ValidationDetectionConfig>,
    first_only: bool,
) -> Vec<ValidationCommandMatch> {
    let mut found = Vec::new();
    if command.trim_matches(is_py_space).is_empty() {
        return found;
    }
    let config = config.unwrap_or_else(|| default_config());
    if !config.enabled {
        return found;
    }
    let recognized = recognized_wrapper_rules(config);
    let rules: Vec<Rule<'_>> = matchers::default_wrapper_rules()
        .iter()
        .map(|rule| (&rule.wrapper, rule.grammar))
        .chain(
            config
                .wrapper_rules
                .iter()
                .chain(&recognized)
                .map(|wrapper| (wrapper, inherited_command_grammar(wrapper))),
        )
        .collect();
    let candidates = enabled_matchers(config);
    let ParsedShellCommand {
        segments,
        operators,
        ..
    } = parse_shell_command(command);
    for (segment_index, segment) in segments.iter().enumerate() {
        let normalized = normalize_segments(segment.clone(), &rules, Vec::new(), Vec::new(), 0);
        for (nested_index, segment) in normalized.into_iter().enumerate() {
            if segment.argv.is_empty() {
                continue;
            }
            let Some(&(matcher, _)) = candidates
                .iter()
                .find(|(matcher, grammar)| matcher_matches(matcher, *grammar, &segment.argv))
            else {
                continue;
            };
            let mut shell_operators = operators.clone();
            shell_operators.extend(segment.shell_operators.iter().cloned());
            found.push(ValidationCommandMatch {
                matcher_id: matcher.id.clone(),
                label: matcher.label.clone(),
                categories: matcher.categories.clone(),
                languages: matcher.languages.clone(),
                command: command.to_owned(),
                normalized_command: shlex::join(&segment.argv),
                evidence_requires_confirmation: requires_confirmation(matcher, &segment.argv),
                bounded_inputs: matcher.bounded_inputs,
                segment_index: segment_index + nested_index,
                segment_count: segments.len() + segment.shell_operators.len(),
                shell_operators,
                normalized_argv: segment.argv,
                wrapper_chain: segment.wrapper_chain,
            });
            if first_only {
                return found;
            }
        }
    }
    found
}

fn enabled_matchers(
    config: &ValidationDetectionConfig,
) -> Vec<(&ValidationCommandMatcher, ArgumentGrammar)> {
    let builtins = matchers::builtin_matchers()
        .iter()
        .filter(|_| config.builtin_matchers_enabled)
        .filter(|row| {
            row.matcher.enabled
                && !config
                    .disabled_builtin_matcher_ids
                    .contains(&row.matcher.id)
        })
        .map(|row| (&row.matcher, row.argument_grammar));
    let custom = config
        .custom_matchers
        .iter()
        .filter(|matcher| matcher.enabled)
        .map(|matcher| (matcher, inherited_argument_grammar(matcher)));
    builtins.chain(custom).collect()
}

/// A configured matcher that reuses a built-in id follows that built-in's grammar.
fn inherited_argument_grammar(matcher: &ValidationCommandMatcher) -> ArgumentGrammar {
    matchers::builtin_matchers()
        .iter()
        .find(|row| row.matcher.id == matcher.id)
        .map_or(ArgumentGrammar::Declared, |row| row.argument_grammar)
}

/// A configured wrapper that reuses a default rule's id follows that rule's grammar.
fn inherited_command_grammar(wrapper: &ValidationCommandWrapper) -> CommandGrammar {
    matchers::default_wrapper_rules()
        .iter()
        .find(|rule| rule.wrapper.id == wrapper.id)
        .map_or(CommandGrammar::Declared, |rule| rule.grammar)
}

fn recognized_wrapper_rules(config: &ValidationDetectionConfig) -> Vec<ValidationCommandWrapper> {
    unique_strings(&config.recognized_wrappers)
        .into_iter()
        .map(|wrapper| {
            let strip = if safe_split(&wrapper) == ["uv", "run"] {
                matchers::UV_RUN_OPTIONS_WITH_VALUES
            } else {
                &[]
            };
            ValidationCommandWrapper {
                id: format!("recognized-wrapper-{}", wrapper_id_suffix(&wrapper)),
                label: format!("Recognized wrapper: {wrapper}"),
                kind: WrapperKind::Prefix,
                delimiter: default_delimiter(),
                strip_options_with_values: strip.iter().map(|o| (*o).to_owned()).collect(),
                prefixes: vec![wrapper],
            }
        })
        .collect()
}

fn normalize_segments(
    tokens: Vec<String>,
    rules: &[Rule<'_>],
    wrapper_chain: Vec<String>,
    shell_operators: Vec<String>,
    depth: usize,
) -> Vec<NormalizedSegment> {
    let start = tokens
        .iter()
        .take_while(|token| looks_like_env_assignment(token))
        .count();
    let tokens = tokens[start..].to_vec();
    let applied = if tokens.is_empty() || depth >= MAX_WRAPPER_NORMALIZATION_DEPTH {
        None
    } else {
        apply_wrapper_rule(&tokens, rules)
    };
    let Some((unwrapped, wrapper_id, nested_operators)) = applied else {
        return vec![NormalizedSegment {
            argv: tokens,
            wrapper_chain,
            shell_operators,
        }];
    };
    let mut chain = wrapper_chain;
    chain.push(wrapper_id);
    let mut operators = shell_operators;
    operators.extend(nested_operators);
    unwrapped
        .into_iter()
        .flat_map(|inner| {
            normalize_segments(inner, rules, chain.clone(), operators.clone(), depth + 1)
        })
        .collect()
}

type Unwrapped = (Vec<Vec<String>>, Vec<String>);

fn apply_wrapper_rule(
    tokens: &[String],
    rules: &[Rule<'_>],
) -> Option<(Vec<Vec<String>>, String, Vec<String>)> {
    let head = command_name(tokens.first()?);
    if LAUNCHERS.iter().any(|launcher| launcher.head == head) {
        let inner = unwrap_validation_launcher_tokens(tokens)?;
        return Some((vec![inner], head, Vec::new()));
    }
    let mut candidates = Vec::new();
    for (index, &(wrapper, grammar)) in rules.iter().enumerate() {
        for prefix in &wrapper.prefixes {
            let prefix_tokens = safe_split(prefix);
            if let Some(consumed) =
                consume_wrapper_prefix(tokens, &prefix_tokens, &wrapper.strip_options_with_values)
            {
                candidates.push((index, wrapper, grammar, prefix_tokens.len(), consumed));
            }
        }
    }
    candidates.sort_by_key(|&(index, _, _, prefix_len, _)| (Reverse(prefix_len), index));
    candidates
        .into_iter()
        .find_map(|(_, wrapper, grammar, _, consumed)| {
            let (unwrapped, operators) = unwrap_matched_rule(tokens, wrapper, grammar, consumed)?;
            Some((unwrapped, wrapper.id.clone(), operators))
        })
}

/// How many tokens `prefix` spans in `tokens`, or `None` when absent.
///
/// A wrapper that declares its value-taking options also accepts options between its
/// prefix words, so `uv --directory <wt> run` matches `uv run`.
fn consume_wrapper_prefix(
    tokens: &[String],
    prefix: &[String],
    options_with_values: &[String],
) -> Option<usize> {
    let (first, rest) = prefix.split_first()?;
    if !matches_command_token(tokens.first()?, first) {
        return None;
    }
    let mut index = 1;
    for expected in rest {
        while !options_with_values.is_empty()
            && tokens
                .get(index)
                .is_some_and(|token| token.starts_with('-'))
        {
            index += if options_with_values.contains(&tokens[index]) {
                2
            } else {
                1
            };
        }
        if tokens.get(index) != Some(expected) {
            return None;
        }
        index += 1;
    }
    Some(index)
}

fn unwrap_matched_rule(
    tokens: &[String],
    wrapper: &ValidationCommandWrapper,
    grammar: CommandGrammar,
    consumed: usize,
) -> Option<Unwrapped> {
    let rest = &tokens[consumed..];
    match wrapper.kind {
        WrapperKind::Prefix => {
            let remaining = if wrapper.strip_options_with_values.is_empty() {
                rest.to_vec()
            } else {
                strip_wrapper_options(rest, &wrapper.strip_options_with_values)
            };
            Some((vec![remaining], Vec::new()))
        }
        WrapperKind::Delimiter => {
            let inner = match grammar {
                CommandGrammar::Nice => unwrap_nice_tokens(tokens)?,
                CommandGrammar::Env => unwrap_env_tokens(tokens, None)?,
                CommandGrammar::Declared => {
                    let at = rest.iter().position(|token| *token == wrapper.delimiter)?;
                    rest[at + 1..].to_vec()
                }
            };
            Some((vec![inner], Vec::new()))
        }
        WrapperKind::CommandString => match rest {
            [] => Some((vec![Vec::new()], Vec::new())),
            [script] => {
                let parsed = parse_shell_command(script);
                Some((parsed.segments, parsed.operators))
            }
            _ => Some((vec![rest.to_vec()], Vec::new())),
        },
    }
}

/// The command `nice` runs, with or without its `--` separator.
fn unwrap_nice_tokens(tokens: &[String]) -> Option<Vec<String>> {
    if !matches_command_token(tokens.first()?, "nice") {
        return None;
    }
    let mut cursor = 1;
    match tokens.get(cursor).map(String::as_str) {
        Some("-n") => {
            if !tokens
                .get(cursor + 1)
                .is_some_and(|level| signed_digits(level))
            {
                return None;
            }
            cursor += 2;
        }
        Some(token) if attached_nice_level(token) => cursor += 1,
        _ => {}
    }
    if tokens.get(cursor).is_some_and(|token| token == "--") {
        cursor += 1;
    }
    if tokens
        .get(cursor)
        .is_none_or(|token| token.starts_with('-'))
    {
        return None;
    }
    Some(tokens[cursor..].to_vec())
}

/// Python's `\d+` over a whole string.
fn digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(pystr::is_decimal)
}

/// `[+-]?\d+`.
fn signed_digits(text: &str) -> bool {
    digits(text.strip_prefix(['+', '-']).unwrap_or(text))
}

/// `(?:-n[+-]?|-)\d+`.
fn attached_nice_level(token: &str) -> bool {
    token.strip_prefix("-n").is_some_and(signed_digits)
        || token.strip_prefix('-').is_some_and(digits)
}

fn matcher_matches(
    matcher: &ValidationCommandMatcher,
    grammar: ArgumentGrammar,
    tokens: &[String],
) -> bool {
    matcher.prefixes.iter().any(|prefix| {
        let prefix_tokens = safe_split(prefix);
        if prefix_tokens.is_empty() || !starts_with_command_prefix(tokens, &prefix_tokens) {
            return false;
        }
        let includes = |arg: &String| tokens_include_arg(tokens, arg);
        if matcher.forbidden_args_any.iter().any(includes)
            || matcher.non_executing_args_any.iter().any(includes)
        {
            return false;
        }
        if grammar == ArgumentGrammar::PipAudit {
            let refused: Vec<&str> = matcher
                .forbidden_args_any
                .iter()
                .chain(&matcher.non_executing_args_any)
                .map(String::as_str)
                .collect();
            if pip_audit_has_nonchecking_option(&tokens[prefix_tokens.len()..], &refused) {
                return false;
            }
        }
        (matcher.required_args_all.is_empty() || matcher.required_args_all.iter().all(includes))
            && (matcher.required_args_any.is_empty()
                || matcher.required_args_any.iter().any(includes))
    })
}

fn requires_confirmation(matcher: &ValidationCommandMatcher, tokens: &[String]) -> bool {
    let skip = matcher
        .prefixes
        .iter()
        .map(|prefix| safe_split(prefix))
        .filter(|prefix| !prefix.is_empty() && starts_with_command_prefix(tokens, prefix))
        .map(|prefix| prefix.len())
        .max()
        .unwrap_or(0);
    let arguments = &tokens[skip..];
    if matcher
        .evidence_weakening_args_any
        .iter()
        .any(|arg| tokens_include_arg(arguments, arg))
    {
        return true;
    }
    matcher
        .evidence_weakening_bare_args_after
        .iter()
        .any(|prefix| {
            let prefix_tokens = safe_split(prefix);
            starts_with_command_prefix(tokens, &prefix_tokens)
                && tokens
                    .get(prefix_tokens.len())
                    .is_some_and(|next| !next.starts_with('-'))
        })
}

fn strip_wrapper_options(tokens: &[String], options_with_values: &[String]) -> Vec<String> {
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if token == "--" {
            return tokens[index + 1..].to_vec();
        }
        if !token.starts_with('-') {
            return tokens[index..].to_vec();
        }
        index += if options_with_values.contains(token) {
            2
        } else {
            1
        };
    }
    Vec::new()
}

/// Whether a pip-audit run audits something other than the environment, or skips checks.
///
/// Option values are consumed before project paths are looked for.
fn pip_audit_has_nonchecking_option(args: &[String], refused: &[&str]) -> bool {
    const VALUE_OPTIONS: &[&str] = &[
        "--format",
        "--vulnerability-service",
        "--osv-url",
        "--cache-dir",
        "--progress-spinner",
        "--timeout",
        "--index-url",
        "--extra-index-url",
        "--output",
    ];
    const OPTIONAL_OPTIONS: &[&str] = &["--desc", "--aliases"];
    const FLAG_OPTIONS: &[&str] = &["--strict", "--verbose", "--require-hashes"];
    let mut cursor = 0;
    while let Some(token) = args.get(cursor) {
        cursor += 1;
        if token == "--" {
            return cursor < args.len();
        }
        if token.starts_with("--") {
            let (option, attached) = match token.split_once('=') {
                Some((option, _)) => (option, true),
                None => (token.as_str(), false),
            };
            if refused.iter().any(|arg| arg.starts_with(option)) {
                return true;
            }
            let mut known = VALUE_OPTIONS
                .iter()
                .chain(OPTIONAL_OPTIONS)
                .chain(FLAG_OPTIONS)
                .filter(|arg| arg.starts_with(option));
            let (Some(matched), None) = (known.next(), known.next()) else {
                return true;
            };
            // A separate value follows a value option, and may follow an optional one.
            let takes_next = VALUE_OPTIONS.contains(matched)
                || (OPTIONAL_OPTIONS.contains(matched)
                    && args
                        .get(cursor)
                        .is_some_and(|value| matches!(value.as_str(), "on" | "off" | "auto")));
            if takes_next && !attached {
                cursor += 1;
            }
            continue;
        }
        if token == "-" || !token.starts_with('-') {
            return true;
        }
        let bundle: Vec<char> = token.chars().collect();
        for (index, &option) in bundle.iter().enumerate().skip(1) {
            if "dVlhr".contains(option) {
                return true;
            }
            if "fso".contains(option) {
                // An attached value consumes the rest of a short-option bundle.
                if index == bundle.len() - 1 {
                    cursor += 1;
                }
                break;
            }
            if !"vS".contains(option) {
                return true;
            }
        }
    }
    false
}

fn tokens_include_arg(tokens: &[String], arg: &str) -> bool {
    tokens.iter().any(|token| {
        token == arg
            || token
                .strip_prefix(arg)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

fn looks_like_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut letters = name.chars().filter(|c| *c != '_').peekable();
    letters.peek().is_some()
        && letters.all(pystr::is_alnum)
        && !name.chars().next().is_some_and(pystr::is_digit)
}

fn starts_with_command_prefix(tokens: &[String], prefix: &[String]) -> bool {
    let Some((first, rest)) = prefix.split_first() else {
        return false;
    };
    tokens.len() >= prefix.len()
        && matches_command_token(&tokens[0], first)
        && tokens[1..prefix.len()] == *rest
}

fn matches_command_token(token: &str, expected: &str) -> bool {
    token == expected
        || (!expected.contains('/')
            && token.trim_end_matches('/').rsplit('/').next() == Some(expected))
}

/// `pathlib.Path(token).name.lower()`.
fn command_name(token: &str) -> String {
    pystr::path_name(token).to_lowercase()
}

fn wrapper_id_suffix(wrapper: &str) -> String {
    let pieces = safe_split(wrapper);
    let joined = if pieces.is_empty() {
        wrapper.to_owned()
    } else {
        pieces.join("-")
    };
    let suffix: String = joined
        .chars()
        .map(|c| if pystr::is_alnum(c) { c } else { '-' })
        .collect();
    let suffix = suffix.trim_matches('-');
    if suffix.is_empty() {
        "custom".to_owned()
    } else {
        suffix.to_owned()
    }
}

fn unique_strings(values: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for value in values {
        let value = value.trim_matches(is_py_space);
        if !value.is_empty() && !unique.iter().any(|seen| seen == value) {
            unique.push(value.to_owned());
        }
    }
    unique
}
