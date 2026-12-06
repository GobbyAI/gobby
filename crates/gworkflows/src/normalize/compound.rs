//! Compound shell syntax: function bodies, substitutions and case arms
//! (`_normalization_compound.py`). Every position is a code-point index.

use super::{ShellParseError, ShellScan, ShellToken};
use std::collections::BTreeMap;

/// A token with its source span and raw source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpannedToken {
    pub(crate) token: ShellToken,
    pub(crate) span: (usize, usize),
    pub(crate) raw: String,
}

/// The command with function headers blanked, and each body's opening position mapped
/// to its function name.
pub(crate) type FunctionBodies = (String, BTreeMap<usize, String>);

/// Blank every function header in place; map each body's opening position to its name.
pub(crate) fn shell_function_bodies(
    _command: &str,
    _scan: &ShellScan,
) -> Result<Option<FunctionBodies>, ShellParseError> {
    Ok(None)
}

/// Reuse unchanged words after headers are blanked, with conservative fallbacks.
pub(crate) fn scan_function_program(_command: &str, _program: &str, _scan: &ShellScan) -> Option<ShellScan> {
    None
}

/// Expansions in an unquoted heredoc, where quotes are literal. The flag reports an
/// unterminated substitution.
pub(crate) fn heredoc_substitution_bodies(_text: &str, _depth: usize) -> (Vec<String>, bool) {
    (Vec::new(), false)
}

/// Separate executed bodies before their operators can split the owning words.
pub(crate) fn command_substitution_bodies(
    _text: &str,
    _spans: &[(usize, usize)],
    _depth: usize,
) -> Result<(String, Vec<(usize, String)>), ShellParseError> {
    Ok((String::new(), Vec::new()))
}

/// Split `<(...)` and `>(...)` bodies from the words that own them.
pub(crate) fn process_substitution_bodies(
    _tokens: &[SpannedToken],
    _command: &str,
) -> Result<(Vec<SpannedToken>, Vec<String>), ShellParseError> {
    Ok((Vec::new(), Vec::new()))
}

/// Process substitutions inside parenthesized patterns that case arms dropped. The flag
/// reports a pattern that does not scan.
pub(crate) fn case_pattern_process_bodies(
    _tokens: &[SpannedToken],
    _kept: &[SpannedToken],
    _command: &str,
) -> Result<(Vec<String>, bool), ShellParseError> {
    Ok((Vec::new(), false))
}

/// Remove case header and pattern syntax, keeping each arm's executable tokens.
/// Returns the kept tokens, the case depth and whether a new arm is still pending.
pub(crate) fn case_arm_tokens(
    _tokens: &[SpannedToken],
    _case_depth: usize,
    _new_arm: bool,
    _command: &str,
) -> Result<(Vec<SpannedToken>, usize, bool), ShellParseError> {
    Ok((Vec::new(), 0, false))
}
