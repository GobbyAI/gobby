//! Shell variable bindings a segment proves literal (`_normalization_bindings.py`).

use std::collections::{BTreeMap, BTreeSet};

/// Whether Bash gives `variable` ordinary scalar expansion semantics.
pub(crate) fn loop_binding_variable_is_stable(_variable: &str) -> bool {
    false
}

/// Prove a source word contains no active Bash expansion or glob syntax.
pub(crate) fn raw_shell_word_is_literal(_raw_word: &str) -> bool {
    false
}

/// Prove every word in a `for <var> in ...` header is a literal path.
pub(crate) fn loop_header_words_are_literal(_words: &[String], _raw_words: &[String]) -> bool {
    false
}

/// Variables whose command-local attributes make loop binding unsafe.
pub(crate) fn shell_loop_binding_disqualifications(_words: &[String]) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Whether a segment is only `set` toggling expansion-neutral shell options.
pub(crate) fn shell_option_setup(_words: &[String], _raw_words: &[String]) -> bool {
    false
}

/// Each name a bare-assignment segment assigns, in first-assignment order, with its
/// literal value or `None`. `None` overall means the segment is not all bare assignments.
pub(crate) fn literal_assignment_values(
    _words: &[String],
    _raw_words: &[String],
    _bound: Option<&BTreeMap<String, String>>,
) -> Option<Vec<(String, Option<String>)>> {
    None
}

/// Absolute literal bindings of a bare-assignment segment, else `None`.
pub(crate) fn literal_assignment_bindings(
    _words: &[String],
    _raw_words: &[String],
    _bound: Option<&BTreeMap<String, String>>,
) -> Option<Vec<(String, String)>> {
    None
}

/// `(variable, literal suffix)` for one exact double-quoted expansion.
pub(crate) fn plain_loop_binding_reference(
    _path: &str,
    _words: &[String],
    _raw_words: &[String],
) -> Option<(String, String)> {
    None
}

/// Prove that one simple shell segment cannot rebind `variable`.
pub(crate) fn shell_segment_preserves_loop_binding(
    _words: &[String],
    _variable: &str,
    _command_is_known: bool,
) -> bool {
    false
}

/// Literal scalar assignments that open a command and reach only its first command.
///
/// Every leading assignment must be literal; a substitution, marker or pipeline ends the
/// proof, and the bindings go to the first non-assignment segment and are then dropped.
#[derive(Debug, Clone)]
pub(crate) struct LeadingLiteralBindings {
    values: BTreeMap<String, String>,
    leading: bool,
}

impl Default for LeadingLiteralBindings {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            leading: true,
        }
    }
}

impl LeadingLiteralBindings {
    /// Record an assignment-only segment, or return the bindings this segment may use.
    pub(crate) fn segment(
        &mut self,
        _words: &[String],
        _raw_words: &[String],
        _before: Option<&str>,
        _after: Option<&str>,
    ) -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}
