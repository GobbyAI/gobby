//! CPython `shlex` in POSIX mode: `split` (with `comments=False`), `join` and `quote`.
//!
//! Signature-level stub; the lexer lands with the classifier's green commit.

/// The `ValueError` messages CPython's `shlex.split` raises.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShlexError {
    /// Input ended inside a single- or double-quoted string.
    #[error("No closing quotation")]
    NoClosingQuotation,
    /// Input ended right after an escape character.
    #[error("No escaped character")]
    NoEscapedCharacter,
}

/// Split `text` into words as `shlex.split(text)` does.
pub fn split(_text: &str) -> Result<Vec<String>, ShlexError> {
    Ok(Vec::new())
}

/// Join `args` into one shell-escaped string as `shlex.join(args)` does.
pub fn join<I, S>(_args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    String::new()
}

/// Return a shell-escaped form of `text` as `shlex.quote(text)` does.
pub fn quote(_text: &str) -> String {
    String::new()
}

/// Tokenized shell segments, the operators joining them, and the shell features seen.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ParsedShellCommand {
    /// The words of each command segment, redirections and their targets removed.
    pub segments: Vec<Vec<String>>,
    /// The control operators between segments, newline included.
    pub operators: Vec<String>,
    /// A redirection operator appeared.
    pub redirected: bool,
    /// An unquoted or double-quoted `$` or backquote appeared.
    pub expanded: bool,
    /// An unquoted `#` started a shell comment.
    pub commented: bool,
}

/// Tokenize a shell command while preserving its control operators.
pub fn parse_shell_command(_command: &str) -> ParsedShellCommand {
    ParsedShellCommand::default()
}

/// Split a shell command into token segments separated by shell operators.
pub fn shell_command_segments(_command: &str) -> Vec<Vec<String>> {
    Vec::new()
}

/// Whether `command` holds a parameter, arithmetic or command expansion outside single quotes.
pub fn has_shell_expansion(_command: &str) -> bool {
    false
}

/// Split `value` as [`split`] does, falling back to whitespace words when it refuses.
pub fn safe_split(_value: &str) -> Vec<String> {
    Vec::new()
}
