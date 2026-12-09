//! Shell command and source normalization shared by rule evaluation, and the Python text
//! semantics they depend on.

mod ansi_c;
pub mod python_source;
// Segment classification is wired into canonical normalization by RULE-N2.
macro_rules! dormant_modules {
    ($($name:ident),* $(,)?) => {
        $(
            #[cfg_attr(
                not(test),
                allow(dead_code, reason = "segment classifiers are wired in by RULE-N2")
            )]
            mod $name;
        )*
    };
}
dormant_modules!(
    archives,
    commands,
    compound,
    env,
    execution,
    git,
    interpreter_segments,
    navigation,
    operands,
    patch,
    perl,
    pipeline,
    redirects,
    sed,
    segments,
);
// Condition path helpers use `pure_path` and `join`; the classifiers arrive with RULE-N2.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "segment classifiers are wired in by RULE-N2")
)]
pub(crate) mod paths;
// The workspace write helper reads `path_is_unresolved`; the write metadata arrives with RULE-N2.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "segment classifiers are wired in by RULE-N2")
)]
pub(crate) mod metadata;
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
