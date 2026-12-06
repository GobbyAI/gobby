//! Shell command normalization and the Python text semantics it depends on.

mod ansi_c;
pub(crate) mod pyre;
// Segment and rule-normalization callers arrive in the next port pair.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "lexical helpers used by the next normalization pair"
    )
)]
mod shell;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "stdin consumers arrive with segments")
)]
mod stdin;
mod syntax;
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "wrapper consumers arrive with segments and RULE-N2"
    )
)]
pub(crate) mod words;

pub use shell::{
    HeredocBody, ShellDialect, ShellParseError, ShellScan, ShellToken, extract_heredoc_bodies,
    scan_shell_command, tokenize_shell_command,
};

#[cfg(test)]
#[path = "normalize/tests.rs"]
mod tests;
