//! Section body lines, Target inventories and path normalization, as Python's
//! `gobby.plans.semantic_lint` reads them.

use std::collections::BTreeSet;

use crate::document::PlanSection;

/// The section's body lines, without its heading, its kind marker and, when `skip_fenced`,
/// fenced blocks; with `before_acceptance`, only the lines before `**Acceptance:**`.
pub fn section_body_lines<'a>(
    _lines: &[&'a str],
    _section: &PlanSection<'_>,
    _before_acceptance: bool,
    _skip_fenced: bool,
) -> Vec<&'a str> {
    Vec::new()
}

/// The header content and continuation lines of each Target/Targets block.
pub fn target_block_lines<'a>(_lines: &[&'a str], _section: &PlanSection<'_>) -> Vec<&'a str> {
    Vec::new()
}

/// The header content and continuation lines of each `Consumers unchanged:` block.
pub fn unchanged_block_lines<'a>(_lines: &[&'a str], _section: &PlanSection<'_>) -> Vec<&'a str> {
    Vec::new()
}

/// Normalized paths named in the section's Target/Targets inventory.
pub fn collect_target_inventory(_lines: &[&str], _section: &PlanSection<'_>) -> BTreeSet<String> {
    BTreeSet::new()
}

/// The primary path of each inventory entry: its first backticked span, else its first
/// comma-separated token, ignoring anything after `" — "`.
pub fn collect_strict_target_inventory(
    _lines: &[&str],
    _section: &PlanSection<'_>,
) -> BTreeSet<String> {
    BTreeSet::new()
}

/// A task description's Targets entries, skipping fenced examples as plans do.
pub fn description_target_lines(_description: &str) -> Vec<&str> {
    Vec::new()
}

/// Paths named in a task description's Targets, read with the plan inventory grammar.
/// As in Python, fenced blocks are read too.
pub fn collect_description_target_inventory(_description: &str) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Concrete Target entries in one inventory line, without the prose suffix allow-list.
pub fn find_target_paths_in_text(_text: &str) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Normalize an explicitly declared repository path, extensionless files included.
pub fn normalize_target_path(_value: &str) -> Option<String> {
    None
}

/// Concrete file paths in Markdown or prose: backticked spans, then bare path tokens.
pub fn find_file_paths_in_text(_text: &str) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Normalize a prose artifact reference to a comparable file path.
pub fn normalize_file_path(_value: &str) -> Option<String> {
    None
}
