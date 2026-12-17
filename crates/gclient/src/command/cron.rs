//! Dormant operator cron reads, as `gobby cron` prints them (`src/gobby/cli/cron.py`).

use std::path::Path;

use super::operator::{OperatorClient, OperatorOutput};
use super::CommandError;

#[cfg(test)]
#[path = "../../tests/cron_verb.rs"]
mod tests;

pub async fn run(_arguments: &[String], _cwd: &Path, _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput::from_error(CommandError::usage("cron is not implemented"))
}
