use std::collections::BTreeSet;

use super::FactReads;
use super::validation_cover::ValidationRun;

pub(super) struct ValidationFailureInput<'a> {
    pub session_id: &'a str,
    pub project_path: Option<&'a str>,
    pub execution_home: Option<&'a str>,
    pub owner_handoff: bool,
    pub foreign_paths: &'a BTreeSet<String>,
}

pub(super) async fn uncovered_failure_commands(
    _reads: &dyn FactReads,
    _runs: &[ValidationRun],
    _input: &ValidationFailureInput<'_>,
) -> Vec<String> {
    Vec::new()
}

async fn surviving_path_failure(
    _reads: &dyn FactReads,
    _failure: &ValidationRun,
    _input: &ValidationFailureInput<'_>,
) -> Option<ValidationRun> {
    None
}

#[cfg(test)]
#[path = "validation_failures_tests.rs"]
mod tests;
