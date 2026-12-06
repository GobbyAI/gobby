//! Shell command normalization and the Python text semantics it depends on.

pub(crate) mod pyre;
mod shell;

pub use shell::{
    HeredocBody, ShellDialect, ShellParseError, ShellScan, ShellToken, extract_heredoc_bodies,
    scan_shell_command, tokenize_shell_command,
};

#[cfg(test)]
#[path = "normalize/tests.rs"]
mod tests;
