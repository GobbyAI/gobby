//! Dormant operator comms reads, as `gobby comms` prints them
//! (`src/gobby/cli/communications.py`).

use super::operator::{OperatorClient, OperatorOutput};

#[cfg(test)]
#[path = "../../tests/comms_verb.rs"]
mod tests;

pub async fn run(_arguments: &[String], _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput::default()
}
