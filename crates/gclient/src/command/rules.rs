//! Dormant operator rule reads, as `gobby rules` prints them (`src/gobby/cli/rules.py`).

use std::path::Path;

use super::operator::{OperatorClient, OperatorOutput};

#[cfg(test)]
#[path = "../../tests/rules_verb.rs"]
mod tests;

/// Run the dormant rules group using arguments after `rules`.
pub async fn run(_arguments: &[String], _cwd: &Path, _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput {
        exit: 70,
        stderr: "rule commands are unavailable\n".into(),
        ..OperatorOutput::default()
    }
}
