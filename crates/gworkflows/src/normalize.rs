//! Shell command and source normalization shared by rule evaluation, and the Python text
//! semantics they depend on.

mod ansi_c;
// Segment classification is wired into canonical normalization by RULE-N2.
macro_rules! dormant_modules {
    ($($vis:vis $name:ident),* $(,)?) => {
        $(
            #[cfg_attr(
                not(test),
                allow(dead_code, reason = "segment classifiers are wired in by RULE-N2")
            )]
            $vis mod $name;
        )*
    };
}
dormant_modules!(
    archives,
    canonical,
    commands,
    compound,
    pub(crate) cwd,
    env,
    execution,
    git,
    interpreter_segments,
    interpreters,
    mcp,
    pub(crate) metadata,
    pub(crate) navigation,
    notifications,
    operands,
    patch,
    pub(crate) path_scope,
    pub(crate) paths,
    perl,
    pipeline,
    redirects,
    sed,
    pub(crate) segments,
    shell_execution,
    tool_input,
    tools,
);
pub(crate) mod command_match;
pub(crate) mod git_commit;
mod launch;
#[cfg(feature = "test-support")]
pub use canonical::cwd_scoped_segments;
pub(crate) use commands::{shell_command_name, uv::UV_VALUE_OPTIONS};
#[cfg(feature = "test-support")]
pub mod scope_probes;
#[cfg(feature = "test-support")]
pub use cwd::directory_segments as cwd_directory_segments;
#[cfg(feature = "test-support")]
pub mod interpreter_probes;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod probe_json;
pub(crate) mod pyre;
pub mod python_source;
#[cfg(feature = "test-support")]
pub mod regex_probes;
#[cfg(feature = "test-support")]
pub mod tool_probes;
// Segment and rule-normalization callers arrive in the next port pair.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "lexical helpers used by the next normalization pair"
    )
)]
mod shell;
mod shell_workdir;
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

pub(crate) use ansi_c::opens_ansi_c_quote;
pub(crate) use command_match::subjects::{
    AsToken, command_tokens, pipeline_stages, split_segments,
};
pub(crate) use command_match::{shell_input_scripts, wrapper_scripts};
pub(crate) use execution::{SHELLS, shell_execution};
pub(crate) use launch::Reading;
pub(crate) use shell::contains_unexpanded_shell_reference;
pub(crate) use shell::kept_after_redirections;
pub(crate) use shell::substitution::{backtick_body, substitution_end};
pub use shell::{
    HeredocBody, ShellDialect, ShellParseError, ShellScan, ShellToken, extract_heredoc_bodies,
    scan_shell_command, tokenize_shell_command,
};
pub(crate) use syntax::ShellText;

pub use canonical::ShellError;
pub use git::rewrite::applies_rewritten_input;
pub use launch::{LaunchVerdict, PythonParser, provider_launch_verdict};
pub use mcp::normalize_mcp_fields;
pub(crate) use mcp::{call_tool_arguments_refusal, canonical_call_tool_input};
pub use notifications::normalize_notification_input;
pub(crate) use tool_input::{ToolInputError, rule_tool_input_error, tool_input_error};
pub(crate) use tools::paths::{compact_tool_name, original_tool_input_paths};
pub use tools::{
    canonicalize_shell_tool_name, is_shell_tool, normalize_tool_display_fields,
    normalize_tool_fields,
};
pub use {
    path_scope::{EXTRA_TEMP_ROOTS, PROVIDER_USER_DIRECTORIES, current_tool_cwd},
    shell_workdir::{literal_formatter_workdir, literal_shell_workdir},
};

#[cfg(test)]
#[path = "normalize/tests.rs"]
mod tests;
