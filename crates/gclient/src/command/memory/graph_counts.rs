use std::path::Path;

use super::{CommandError, OperatorClient, OperatorOutput};

pub(super) async fn run<'a>(
    _arguments: impl Iterator<Item = &'a str>,
    _cwd: &Path,
    _client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    Err(CommandError::usage("memory graph-counts is unavailable"))
}

#[cfg(test)]
mod tests;
