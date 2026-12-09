//! Code-navigation metadata enters segment classification through this narrow input.
//!
//! The implementation lives with code navigation; classification only passes the
//! words it proved and merges the returned maps the way Python's `dict.update` does.

use serde_json::{Map, Value};

/// How a source read is scoped (`canonical_source_read_scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadScope {
    LineRange,
    ByteRange,
    FullFile,
}

impl ReadScope {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LineRange => "line_range",
            Self::ByteRange => "byte_range",
            Self::FullFile => "full_file",
        }
    }
}

/// Arguments of `source_read_navigation_metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceRead {
    pub(crate) line_count: Option<u64>,
    pub(crate) byte_count: Option<u64>,
    pub(crate) read_scope: ReadScope,
    pub(crate) defer_unresolved: bool,
}

/// Navigation facts for a classified shell segment.
///
/// Every method is infallible. A read failure, refusal or pattern runtime error inside an
/// implementation degrades to the restrictive value: an absent count, a broad scope and
/// no narrow proof. Callers never treat an absent key as proof of anything.
pub(crate) trait Navigation {
    /// `_rebase_navigation_shell_paths(paths, cwd)`.
    fn rebase_paths(&mut self, paths: &[String], cwd: Option<&str>) -> Vec<String>;
    /// `code_navigation.sed_line_count(parts, positional)`.
    fn sed_line_count(&mut self, parts: &[String], positional: &[String]) -> Option<u64>;
    /// `code_navigation.source_read_navigation_metadata(paths, ...)`.
    fn source_read(&mut self, paths: &[String], read: SourceRead) -> Map<String, Value>;
    /// `code_navigation.search_navigation_metadata(paths)`.
    fn search(&mut self, paths: &[String]) -> Map<String, Value>;
    /// `code_navigation.find_navigation_metadata(parts, paths)`.
    fn find(&mut self, parts: &[String], paths: &[String]) -> Map<String, Value>;
    /// The navigation dict of a proven `xargs` reader (`_normalization_base_commands.py:633-656`).
    fn xargs_read(&mut self, reader: &[String], replaced: bool) -> Map<String, Value>;
    /// `(count_option_line_count(parts), count_option_byte_count(parts))`.
    fn head_tail_counts(&mut self, parts: &[String]) -> (Option<u64>, Option<u64>);
    /// `code_navigation.HEAD_TAIL_VALUE_OPTIONS`.
    fn head_tail_value_options(&mut self) -> Vec<String>;
    /// `code_navigation.STDIN_OPERANDS`.
    fn stdin_operands(&mut self) -> Vec<String>;
}
