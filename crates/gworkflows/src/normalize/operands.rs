//! Per-command operand grammars (`_normalization_operands.py`).

use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::collections::BTreeSet;
use std::path::Path;

/// Separate sort's output target from input and option operands.
pub(crate) fn sort_output_paths(_parts: &[String]) -> (bool, Vec<String>) {
    (false, Vec::new())
}

/// Track tar extraction directories without treating archive names as options.
pub(crate) fn tar_extract_paths(_parts: &[String], _cwd: Option<&str>) -> (bool, Vec<String>, bool) {
    (false, Vec::new(), false)
}

/// Resolve `option` exactly or as GNU's unambiguous abbreviation of one of `names`.
pub(crate) fn resolve_long_option<'a, S: AsRef<str>>(_option: &str, _names: &'a [S]) -> Option<&'a str> {
    None
}

/// Operands, the `-t`/`--target-directory` value, and install directory mode.
pub(crate) fn file_command_operands(_cmd: &str, _parts: &[String]) -> (Vec<String>, Option<String>, bool) {
    (Vec::new(), None, false)
}

/// Name copied destinations and, for moves, the removed source paths.
pub(crate) fn file_transfer_paths<B: NodeCheckoutBackend>(
    _cmd: &str,
    _parts: &[String],
    _cwd: Option<&str>,
    _base_cwd: Option<&Path>,
    _reads: &mut CheckoutReads<'_, B>,
) -> Result<Vec<String>, CheckoutReadError> {
    Ok(Vec::new())
}

/// Path operands from a simple `truncate` command.
pub(crate) fn truncate_positional_paths(_parts: &[String]) -> Vec<String> {
    Vec::new()
}

/// Whether curl writes a file, and the output paths it names.
pub(crate) fn curl_output_paths(_parts: &[String]) -> (bool, Vec<String>) {
    (false, Vec::new())
}

/// Search options that take a separate value, for `cmd`.
pub(crate) fn search_value_options(_cmd: &str) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Find an `-e`/`-f` option using the same consuming grammar as positional parsing.
pub(crate) fn search_has_pattern_option(_parts: &[String], _start: usize, _cmd: &str) -> bool {
    false
}

/// Positional operands after `start`, skipping options and their values.
///
/// `option_args` defaults to the search options for `cmd`; `long_options`, when given,
/// collects every long option with its value, in order.
pub(crate) fn shell_positional_args_after(
    _parts: &[String],
    _start: usize,
    _cmd: &str,
    _option_args: Option<&BTreeSet<String>>,
    _long_options: Option<&mut Vec<(String, Option<String>)>>,
) -> Vec<String> {
    Vec::new()
}

/// The active executable from rg's ordered preprocessor options.
pub(crate) fn rg_preprocessor(_parts: &[String]) -> Option<String> {
    None
}

/// Whether a find invocation may mutate matched paths.
pub(crate) fn find_has_mutation_predicate(_parts: &[String]) -> bool {
    false
}

/// Recognize grep recursion flags without treating option operands as flags.
pub(crate) fn grep_is_recursive(_parts: &[String]) -> bool {
    false
}

/// Path operands of rg, grep, git grep and find.
pub(crate) fn search_command_paths(_cmd: &str, _parts: &[String]) -> Vec<String> {
    Vec::new()
}
