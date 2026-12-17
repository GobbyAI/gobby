//! Dormant operator project reads.

use super::{OperatorClient, OperatorOutput};

/// Run the dormant projects group using arguments after `projects`.
pub async fn run(_arguments: &[String], _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: "project commands are unavailable\n".into(),
        ..OperatorOutput::default()
    }
}
