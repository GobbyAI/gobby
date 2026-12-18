//! Dormant `gobby hooks status`, `enable` and `disable`, as `src/gobby/cli/extensions.py`
//! prints them. The current project is the cwd's `.gobby/project.json`.

use std::path::Path;

use crate::command::operator::{OperatorClient, OperatorOutput};

#[cfg(test)]
#[path = "../../../tests/hooks_project_verbs.rs"]
mod tests;

/// `gobby hooks status`. `env` stands in for the process environment.
pub(super) async fn status(
    _arguments: &[&str],
    _cwd: &Path,
    _client: &OperatorClient,
    _env: &dyn Fn(&str) -> Option<String>,
) -> OperatorOutput {
    OperatorOutput::default()
}

/// `gobby hooks enable`.
pub(super) fn enable(_arguments: &[&str], _cwd: &Path) -> OperatorOutput {
    OperatorOutput::default()
}

/// `gobby hooks disable`.
pub(super) fn disable(_arguments: &[&str], _cwd: &Path) -> OperatorOutput {
    OperatorOutput::default()
}
