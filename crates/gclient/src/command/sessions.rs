//! Dormant operator entry point for session commands.

use std::path::Path;

use super::operator::{OperatorClient, OperatorOutput};

pub async fn run(_arguments: &[String], _cwd: &Path, _client: &OperatorClient) -> OperatorOutput {
    OperatorOutput {
        exit: 3,
        ..OperatorOutput::default()
    }
}
