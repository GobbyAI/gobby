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
