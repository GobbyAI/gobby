pub(super) mod heredoc;
mod scan;
pub(super) mod substitution;

use super::pyre::py_isspace;
use super::syntax::{ShellText, fd_duplication_word, fd_output_word};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellDialect {
    #[default]
    Bash,
    Zsh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellToken {
    pub value: String,
    pub quoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeredocBody {
    pub text: String,
    pub quoted: bool,
    pub terminated: bool,
    pub opener: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShellScan {
    pub tokens: Vec<ShellToken>,
    pub spans: Vec<(usize, usize)>,
    pub heredocs: Vec<HeredocBody>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShellParseError {
    UnclosedQuoteOrEscape,
    UnclosedSubstitution,
    UnclosedWordExpansion,
    NestingLimit,
    InvalidAnsiEscape,
    UnrepresentableAnsiScalar,
    PatternRuntime,
}

impl From<fancy_regex::Error> for ShellParseError {
    fn from(_error: fancy_regex::Error) -> Self {
        Self::PatternRuntime
    }
}

/// Scan a command with source offsets measured in Unicode code points.
pub fn scan_shell_command(
    command: &str,
    dialect: ShellDialect,
) -> Result<ShellScan, ShellParseError> {
    scan::scan(&ShellText::new(command), dialect)
}

pub fn tokenize_shell_command(
    command: &str,
    heredoc_bodies: Option<&mut Vec<String>>,
) -> Result<Vec<ShellToken>, ShellParseError> {
    let scan = scan_shell_command(command, ShellDialect::Bash)?;
    if let Some(bodies) = heredoc_bodies {
        bodies.extend(
            scan.heredocs
                .into_iter()
                .filter(|body| body.terminated)
                .map(|body| body.text),
        );
    }
    Ok(scan.tokens)
}

/// Return terminated heredoc bodies, or an empty list when the command cannot be tokenized.
pub fn extract_heredoc_bodies(command: &str) -> Vec<String> {
    let mut bodies = Vec::new();
    if tokenize_shell_command(command, Some(&mut bodies)).is_err() {
        bodies.clear();
    }
    bodies
}

pub(super) const SCRIPT_LIKE: [char; 6] = ['{', '}', '$', ';', '(', ')'];
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$[\p{L}\p{N}_{(@*?#$!\-]|`").expect("unexpanded shell reference pattern")
});
static ENV_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[\p{L}_][\p{L}\p{N}_]*\z").expect("environment name pattern"));

fn input_operator(word: &str) -> bool {
    matches!(word, "<" | "<<" | "<<-" | "<<<")
}
fn output_operator(word: &str) -> bool {
    matches!(
        word,
        ">" | ">>"
            | "1>"
            | "1>>"
            | "2>"
            | "2>>"
            | "&>"
            | "&>>"
            | ">&"
            | ">|"
            | ">>|"
            | "&>|"
            | "&>>|"
            | ">&|"
            | ">>&"
            | ">>&|"
    )
}

pub(super) fn control_word(word: &str) -> bool {
    matches!(word, "&&" | "||" | ";" | "|" | "&" | "\n")
        || input_operator(word)
        || output_operator(word)
}

fn strip_fd(word: &str) -> &str {
    word.trim_start_matches(|ch: char| ch.is_ascii_digit())
}

pub(super) fn is_fd_duplication_token(token: &ShellToken) -> bool {
    !token.quoted && fd_duplication_word(&token.value)
}

pub(super) fn is_shell_input_redirection_token(token: &ShellToken) -> bool {
    !token.quoted && input_operator(strip_fd(&token.value))
}

pub(super) fn is_shell_output_redirection_token(token: &ShellToken) -> bool {
    !token.quoted && (output_operator(&token.value) || fd_output_word(&token.value))
}

pub(super) fn is_unquoted_shell_control_token(token: &ShellToken) -> bool {
    !token.quoted
        && (control_word(&token.value)
            || is_shell_input_redirection_token(token)
            || fd_output_word(&token.value)
            || is_fd_duplication_token(token))
}

pub(super) fn has_shell_input_redirection(tokens: &[ShellToken]) -> bool {
    tokens.iter().any(is_shell_input_redirection_token)
}

pub(super) fn strip_redirections(tokens: &[ShellToken], output: bool) -> Vec<ShellToken> {
    kept_after_redirections(tokens, output)
        .into_iter()
        .map(|index| tokens[index].clone())
        .collect()
}

/// Indices of the tokens `strip_redirections` keeps, for callers that need token identity.
pub(super) fn kept_after_redirections(tokens: &[ShellToken], output: bool) -> Vec<usize> {
    let is_redirect = if output {
        is_shell_output_redirection_token
    } else {
        is_shell_input_redirection_token
    };
    let mut kept = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        index += 1;
        if output && is_fd_duplication_token(token) {
            continue;
        }
        if is_redirect(token) {
            if tokens
                .get(index)
                .is_some_and(|next| !is_unquoted_shell_control_token(next))
            {
                index += 1;
            }
        } else {
            kept.push(index - 1);
        }
    }
    kept
}

pub(super) fn is_env_assignment(part: &str) -> bool {
    part.split_once('=')
        .is_some_and(|(name, _)| ENV_NAME.is_match(name))
}

pub(super) fn shell_positional_args(parts: &[String]) -> Vec<&str> {
    parts
        .iter()
        .skip(1)
        .map(String::as_str)
        .filter(|part| !part.is_empty() && !control_word(part) && !part.starts_with('-'))
        .collect()
}

pub(super) fn looks_file_like(candidate: &str) -> bool {
    !candidate.is_empty()
        && !candidate.contains(SCRIPT_LIKE)
        && (candidate.contains('/') || candidate.contains('.') && !matches!(candidate, "." | ".."))
}

pub(super) fn contains_unexpanded_shell_reference(path: &str) -> bool {
    REFERENCE.is_match(path)
}

pub(super) fn looks_path_target(candidate: &str) -> bool {
    !candidate.is_empty()
        && !control_word(candidate)
        && !candidate.starts_with(['-', '&'])
        && (contains_unexpanded_shell_reference(candidate) || !candidate.contains(SCRIPT_LIKE))
}

pub(super) fn is_dynamic_program_word(word: &str) -> bool {
    !word.starts_with('(')
        && !word
            .strip_prefix("[[")
            .and_then(|tail| tail.chars().next())
            .is_some_and(py_isspace)
        && contains_unexpanded_shell_reference(word)
}

pub(super) fn input_redirection_paths(tokens: &[ShellToken]) -> Vec<&str> {
    let mut paths = Vec::new();
    for pair in tokens.windows(2) {
        let candidate = pair[1].value.as_str();
        if is_shell_input_redirection_token(&pair[0])
            && strip_fd(&pair[0].value) == "<"
            && !is_unquoted_shell_control_token(&pair[1])
            && looks_path_target(candidate)
            && !paths.contains(&candidate)
        {
            paths.push(candidate);
        }
    }
    paths
}

pub(super) fn quoted_tilde_word(value: &str, raw: &str) -> bool {
    value.starts_with('~')
        && raw
            .split('/')
            .next()
            .is_some_and(|prefix| prefix.contains(['\'', '"', '\\']))
}
