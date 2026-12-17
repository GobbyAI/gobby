//! Dormant operator commands for skills.

use super::operator::{OperatorClient, OperatorOutput};
use super::CommandError;

pub async fn run(_arguments: &[String], _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput::from_error(CommandError::usage("skills commands are unavailable"))
}

#[cfg(test)]
mod tests;
