use std::path::Path;
use std::time::Duration;

use gobby_core::json::{dumps, Json, Style, PYTHON};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use super::ReadCommand;
use super::{
    escape_terminal_text, parse_read, resolve_project, stdout, CommandError, OperatorClient,
    OperatorOutput,
};

const COMMAND: &str = "gobby memory graph-counts";
const USAGE: &str = "Usage: gobby memory graph-counts [OPTIONS]";
const COUNTS_DEADLINE: Duration = Duration::from_secs(30);
const HELP: &str = concat!(
    "Usage: gobby memory graph-counts [OPTIONS]\n\n",
    "  Show actual FalkorDB knowledge graph counts.\n\n",
    "Options:\n",
    "  -p, --project TEXT  Project (name or UUID)\n",
    "  --json              Print raw JSON response\n",
    "  --help              Show this message and exit.\n",
);

pub(super) async fn run<'a>(
    arguments: impl Iterator<Item = &'a str>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let ReadCommand::Read { project, json } = parse_read(arguments, USAGE, COMMAND, true)? else {
        return Ok(stdout(HELP.into()));
    };

    let health = client
        .request(Method::GET, &["api", "health"], &[], None, None)
        .await
        .map_err(|error| failure(format!("Daemon not running: {}", error.message)))?;
    if health.status != StatusCode::OK {
        return Err(failure(format!(
            "Daemon not running: HTTP {}",
            health.status.as_u16()
        )));
    }

    let project = resolve_project(client, cwd, project).await?;
    let query = project.as_deref().map(|id| [("project_id", id)]);
    let reply = match client
        .request_with_deadline(
            Method::GET,
            &["api", "memories", "graph", "counts"],
            query.as_ref().map_or(&[], |pairs| pairs.as_slice()),
            None,
            None,
            COUNTS_DEADLINE,
        )
        .await
    {
        Ok(reply) => reply,
        Err(error) => {
            return Ok(OperatorOutput {
                exit: 1,
                stdout: format!(
                    "Error: Could not reach daemon — is it running? ({})\n",
                    error.message
                ),
                ..OperatorOutput::default()
            })
        }
    };
    if !reply.status.is_success() {
        let detail = reply
            .body
            .map_or_else(|| "non-JSON response".into(), |body| body.to_string());
        let detail = escape_terminal_text(&detail);
        return Err(failure(format!(
            "Count failed (HTTP {}): {detail}",
            reply.status.as_u16()
        )));
    }
    let body = reply
        .body
        .ok_or_else(|| failure("Invalid response from daemon: expected JSON"))?;
    if json {
        let style = Style {
            sort_keys: true,
            ..PYTHON
        };
        let output = dumps(&Json::from(&body), style)
            .map_err(|_| failure("Invalid response from daemon: could not format JSON"))?;
        return Ok(stdout(format!("{output}\n")));
    }
    let counts: GraphCounts = serde_json::from_value(body)
        .map_err(|_| failure("Invalid response from daemon: expected graph counts"))?;
    Ok(stdout(counts.render(project.as_deref())))
}

fn failure(message: impl std::fmt::Display) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {message}"),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GraphCounts {
    graph: Option<String>,
    total_nodes: u64,
    memory_nodes: u64,
    entity_nodes: u64,
    code_symbol_nodes: u64,
    relationships: u64,
    entity_relationships: u64,
    mentioned_in_relationships: u64,
    relates_to_code_relationships: u64,
}

impl GraphCounts {
    fn render(&self, project: Option<&str>) -> String {
        let scope = project.map_or_else(
            || "all projects".into(),
            |id| format!("project {}", escape_terminal_text(id)),
        );
        let graph = escape_terminal_text(self.graph.as_deref().unwrap_or("gobby_kg"));
        format!(
            "Knowledge graph counts for {scope}:\n  Graph: {graph}\n  Nodes: {} total\n    Memory: {}\n    Entity: {}\n    CodeSymbol: {}\n  Relationships: {} total\n    Entity: {}\n    MENTIONED_IN: {}\n    RELATES_TO_CODE: {}\n",
            self.total_nodes,
            self.memory_nodes,
            self.entity_nodes,
            self.code_symbol_nodes,
            self.relationships,
            self.entity_relationships,
            self.mentioned_in_relationships,
            self.relates_to_code_relationships,
        )
    }
}

#[cfg(test)]
mod tests;
