//! Dormant operator commands for memories.

use std::path::Path;

use super::operator::{OperatorClient, OperatorOutput};
use super::CommandError;

pub async fn run(_arguments: &[String], _cwd: &Path, _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput::from_error(CommandError::usage("memory command is unavailable"))
}

#[cfg(test)]
mod tests;
