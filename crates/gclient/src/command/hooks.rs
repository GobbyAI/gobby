//! Dormant operator hook verbs, as `gobby hooks list` and `gobby hooks test` print them
//! (`src/gobby/cli/extensions.py`).

use std::path::Path;

use super::operator::{OperatorClient, OperatorOutput};

#[cfg(test)]
#[path = "../../tests/hooks_verb.rs"]
mod tests;

/// Runs `gobby hooks <arguments>`.
pub async fn run(_arguments: &[String], _cwd: &Path, _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput::default()
}
