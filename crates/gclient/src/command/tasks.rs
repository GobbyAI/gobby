//! Dormant operator task reads.

use std::path::Path;

use super::{OperatorClient, OperatorOutput};

/// Run the dormant tasks group using arguments after `tasks`.
pub async fn run(_arguments: &[String], _cwd: &Path, _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: "task commands are unavailable\n".into(),
        ..OperatorOutput::default()
    }
}
