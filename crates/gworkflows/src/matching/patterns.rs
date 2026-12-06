//! Compiled user patterns use the linear regex engine first.

use std::error::Error;
use std::fmt;

/// The engine selected when compiling a user pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternEngine {
    Linear,
    Fancy,
}

enum CompiledEngine {
    Linear(regex::Regex),
    Fancy(fancy_regex::Regex),
}

/// A reusable user pattern with its selected engine and flag metadata.
pub struct CompiledPattern {
    engine: CompiledEngine,
    verbose: bool,
}

impl fmt::Debug for CompiledPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPattern")
            .field("engine", &self.engine())
            .field("verbose", &self.verbose)
            .finish_non_exhaustive()
    }
}

/// Why the linear engine rejected the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinearCompileErrorKind {
    Syntax,
    CompiledTooBig,
    Other,
}

/// The stage at which the fallback engine rejected the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackCompileErrorKind {
    Parse,
    Compile,
    Other,
}

/// Both engines rejected the pattern. The error retains only source-free details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatternIncompatible {
    pub linear: LinearCompileErrorKind,
    pub fallback: FallbackCompileErrorKind,
    pub verbose: bool,
}

impl fmt::Display for PatternIncompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pattern rejected by both regex engines (linear {:?}, fallback {:?})",
            self.linear, self.fallback
        )
    }
}

impl Error for PatternIncompatible {}

/// A failure while searching with a compiled fallback pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternRuntimeError {
    BacktrackLimitExceeded,
    StackOverflow,
    Other,
}

impl fmt::Display for PatternRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BacktrackLimitExceeded => "pattern search exceeded the backtracking limit",
            Self::StackOverflow => "pattern search exhausted the backtracking stack",
            Self::Other => "fallback pattern search failed",
        })
    }
}

impl Error for PatternRuntimeError {}

/// Compile the exact user pattern, trying the fallback only on a linear-engine error.
pub fn compile(pattern: &str) -> Result<CompiledPattern, PatternIncompatible> {
    let verbose = uses_verbose_flag(pattern);
    let engine = match regex::Regex::new(pattern) {
        Ok(regex) => CompiledEngine::Linear(regex),
        Err(linear) => {
            let regex =
                fancy_regex::Regex::new(pattern).map_err(|fallback| PatternIncompatible {
                    linear: match linear {
                        regex::Error::Syntax(_) => LinearCompileErrorKind::Syntax,
                        regex::Error::CompiledTooBig(_) => LinearCompileErrorKind::CompiledTooBig,
                        _ => LinearCompileErrorKind::Other,
                    },
                    fallback: match fallback {
                        fancy_regex::Error::ParseError(..) => FallbackCompileErrorKind::Parse,
                        fancy_regex::Error::CompileError(_) => FallbackCompileErrorKind::Compile,
                        _ => FallbackCompileErrorKind::Other,
                    },
                    verbose,
                })?;
            CompiledEngine::Fancy(regex)
        }
    };
    Ok(CompiledPattern { engine, verbose })
}

impl CompiledPattern {
    /// The engine that accepted the pattern.
    pub fn engine(&self) -> PatternEngine {
        match self.engine {
            CompiledEngine::Linear(_) => PatternEngine::Linear,
            CompiledEngine::Fancy(_) => PatternEngine::Fancy,
        }
    }

    /// Whether an inline flag group enables verbose mode.
    pub fn uses_verbose_flag(&self) -> bool {
        self.verbose
    }

    /// Search the subject using the engine selected at compile time.
    pub fn search(&self, subject: &str) -> Result<bool, PatternRuntimeError> {
        self.search_with_fallback(subject, fancy_regex::Regex::is_match)
    }

    fn search_with_fallback(
        &self,
        subject: &str,
        fallback_search: impl FnOnce(&fancy_regex::Regex, &str) -> fancy_regex::Result<bool>,
    ) -> Result<bool, PatternRuntimeError> {
        match &self.engine {
            CompiledEngine::Linear(regex) => Ok(regex.is_match(subject)),
            CompiledEngine::Fancy(regex) => {
                fallback_search(regex, subject).map_err(|error| match error {
                    fancy_regex::Error::RuntimeError(
                        fancy_regex::RuntimeError::BacktrackLimitExceeded,
                    ) => PatternRuntimeError::BacktrackLimitExceeded,
                    fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::StackOverflow) => {
                        PatternRuntimeError::StackOverflow
                    }
                    _ => PatternRuntimeError::Other,
                })
            }
        }
    }

    /// Exercise the fallback error mapping without changing search limits.
    #[doc(hidden)]
    pub fn search_with_injected_fallback_error(
        &self,
        subject: &str,
        error: fancy_regex::Error,
    ) -> Result<bool, PatternRuntimeError> {
        self.search_with_fallback(subject, |_, _| Err(error))
    }
}

// Scan flag-group syntax because an engine may reject the pattern before
// exposing flags. Ignore escaped text, character classes and group comments.
fn uses_verbose_flag(pattern: &str) -> bool {
    let mut rest = pattern.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = match (byte, tail) {
            (b'\\', [_, rest @ ..]) => rest,
            (b'[', tail) => {
                let tail = tail.strip_prefix(b"^").unwrap_or(tail);
                let tail = tail.strip_prefix(b"]").unwrap_or(tail);
                after_unescaped(tail, b']')
            }
            (b'(', [b'?', b'#', comment @ ..]) => after_unescaped(comment, b')'),
            (b'(', [b'?', flags @ ..]) if enables_verbose(flags) => return true,
            _ => tail,
        };
    }
    false
}

fn enables_verbose(flags: &[u8]) -> bool {
    let tail = after_flag_letters(flags);
    let enabled = &flags[..flags.len() - tail.len()];
    let tail = tail.strip_prefix(b"-").map_or(tail, after_flag_letters);
    enabled.contains(&b'x') && matches!(tail.first(), Some(b')' | b':'))
}

fn after_flag_letters(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|byte| !b"aiLmRsUux".contains(byte))
        .unwrap_or(bytes.len());
    &bytes[end..]
}

fn after_unescaped(mut bytes: &[u8], delimiter: u8) -> &[u8] {
    while let Some((&byte, tail)) = bytes.split_first() {
        if byte == delimiter {
            return tail;
        }
        bytes = match (byte, tail) {
            (b'\\', [_, rest @ ..]) => rest,
            _ => tail,
        };
    }
    bytes
}
