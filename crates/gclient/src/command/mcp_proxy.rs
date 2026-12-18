//! Dormant operator mcp-proxy read verbs, as `gobby mcp-proxy` prints them
//! (`src/gobby/cli/mcp_proxy.py` and `src/gobby/cli/mcp_proxy_templates.py`).

use std::path::Path;

use super::operator::{OperatorClient, OperatorOutput};

#[cfg(test)]
#[path = "../../tests/mcp_proxy_verb.rs"]
mod tests;

/// Run the words after `mcp-proxy`. `cwd` locates the project marker.
pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let _ = (arguments, cwd, client);
    OperatorOutput::default()
}
