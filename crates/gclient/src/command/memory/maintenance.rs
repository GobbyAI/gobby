//! Operator commands for daemon-backed memory index maintenance.

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::Value;

use crate::command::click::{option_value_error, Click, ValueOption};
use crate::command::comms::Console;
use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};

mod rebuild;

const PROJECT: ValueOption = ValueOption {
    long: "--project",
    short: Some("-p"),
};
const TIMEOUT: ValueOption = ValueOption {
    long: "--timeout",
    short: None,
};
const SHORT: Duration = Duration::from_secs(30);
const LONG: Duration = Duration::from_secs(600);

const CLEAR: Click<'static> = Click {
    command: "gobby memory clear-graph",
    usage: "Usage: gobby memory clear-graph [OPTIONS]",
};
const INVALIDATE: Click<'static> = Click {
    command: "gobby memory invalidate",
    usage: "Usage: gobby memory invalidate [OPTIONS]",
};
const REBUILD: Click<'static> = Click {
    command: "gobby memory rebuild-graph",
    usage: "Usage: gobby memory rebuild-graph [OPTIONS]",
};
const CROSSREFS: Click<'static> = Click {
    command: "gobby memory rebuild-crossrefs",
    usage: "Usage: gobby memory rebuild-crossrefs [OPTIONS]",
};
const RECONCILE: Click<'static> = Click {
    command: "gobby memory reconcile",
    usage: "Usage: gobby memory reconcile [OPTIONS]",
};
const REINDEX: Click<'static> = Click {
    command: "gobby memory reindex-embeddings",
    usage: "Usage: gobby memory reindex-embeddings [OPTIONS]",
};

const CLEAR_HELP: &str = concat!(
    "\n\n  Clear only the FalkorDB knowledge graph projection (requires running daemon).\n\n",
    "  Deletes the KG projection in FalkorDB and marks affected memories pending so\n",
    "  they can be extracted again. Does not clear vectors, crossrefs, or FTS.\n\n",
    "  Examples:\n\n      gobby memory clear-graph\n\n",
    "      gobby memory clear-graph -p myproject\n\n      gobby memory clear-graph --yes\n\n",
    "Options:\n  -p, --project TEXT  Project (name or UUID)\n",
    "  -y, --yes           Skip confirmation prompt\n  --help              Show this message and exit.\n",
);
const INVALIDATE_HELP: &str = concat!(
    "\n\n  Wipe and rebuild ALL memory indices (embeddings, crossrefs, graph).\n\n",
    "  Clears Qdrant vectors, FalkorDB graph, and crossrefs for the project, then\n",
    "  starts a background rebuild from memory storage. The command returns as soon\n",
    "  as indices are cleared.\n\n  Examples:\n\n      gobby memory invalidate\n\n",
    "      gobby memory invalidate -p myproject\n\n      gobby memory invalidate --yes\n\n",
    "Options:\n  -p, --project TEXT  Project (name or UUID)\n",
    "  -y, --yes           Skip confirmation prompt\n  --help              Show this message and exit.\n",
);
const REBUILD_HELP: &str = concat!(
    "\n\n  Extract entities from memories into the knowledge graph (requires running\n  daemon).\n\n",
    "  Processes all memories through LLM entity extraction and stores results in\n",
    "  FalkorDB. Powers the 3D knowledge graph visualization.\n\n  Examples:\n\n",
    "      gobby memory rebuild-graph\n\n      gobby memory rebuild-graph -p myproject\n\n",
    "      gobby memory rebuild-graph --no-wait\n\nOptions:\n",
    "  -p, --project TEXT  Project (name or UUID)\n",
    "  --wait / --no-wait  Wait for completion by polling daemon status\n",
    "  --timeout INTEGER   Maximum seconds to wait while polling rebuild status\n",
    "                      [default: 600]\n  --help              Show this message and exit.\n",
);
const CROSSREFS_HELP: &str = concat!(
    "\n\n  Rebuild cross-references between memories (requires running daemon).\n\n",
    "  Uses vector similarity to find related memories and create links. These links\n",
    "  power the 2D memory graph visualization.\n\n  Examples:\n\n",
    "      gobby memory rebuild-crossrefs\n\n      gobby memory rebuild-crossrefs -p myproject\n\n",
    "Options:\n  -p, --project TEXT  Project (name or UUID)\n  --help              Show this message and exit.\n",
);
const RECONCILE_HELP: &str = concat!(
    "\n\n  Reconcile Qdrant and FalkorDB with the PostgreSQL hub source of truth.\n\n",
    "  Finds orphaned vectors and graph nodes whose memory IDs no longer exist in the\n",
    "  PostgreSQL hub, and optionally deletes them.\n\n",
    "  Requires the Gobby daemon to be running (delegates via HTTP API).\n\n  Examples:\n\n",
    "      gobby memory reconcile --dry-run\n\n      gobby memory reconcile\n\n",
    "Options:\n  --dry-run  Report orphans without deleting\n  --help     Show this message and exit.\n",
);
const REINDEX_HELP: &str = concat!(
    "\n\n  Regenerate embeddings for all memories.\n\n",
    "  Generates embedding vectors for all stored memories using the configured\n",
    "  embedding model. Useful after changing models or for initial setup.\n\n",
    "  Requires the Gobby daemon to be running (delegates via HTTP API).\n\n  Examples:\n\n",
    "      gobby memory reindex-embeddings\n\nOptions:\n  --help  Show this message and exit.\n",
);

pub(super) async fn run(
    verb: &str,
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    execute(verb, arguments, cwd, client)
        .await
        .unwrap_or_else(|output| output)
}

async fn execute(
    verb: &str,
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let (spec, help, switches, values) = match verb {
        "clear-graph" => (&CLEAR, CLEAR_HELP, &["--yes", "-y"][..], &[PROJECT][..]),
        "invalidate" => (
            &INVALIDATE,
            INVALIDATE_HELP,
            &["--yes", "-y"][..],
            &[PROJECT][..],
        ),
        "rebuild-graph" => (
            &REBUILD,
            REBUILD_HELP,
            &["--wait", "--no-wait"][..],
            &[PROJECT, TIMEOUT][..],
        ),
        "rebuild-crossrefs" => (&CROSSREFS, CROSSREFS_HELP, &[][..], &[PROJECT][..]),
        "reconcile" => (&RECONCILE, RECONCILE_HELP, &["--dry-run"][..], &[][..]),
        _ => (&REINDEX, REINDEX_HELP, &[][..], &[][..]),
    };
    let options = spec.parse(arguments, switches, values)?;
    if options.has("--help") {
        return Ok(spec.help(help));
    }
    spec.exact_positions(&options.positions, &[])?;
    match verb {
        "reconcile" => return reconcile(client, options.has("--dry-run")).await,
        "reindex-embeddings" => return reindex(client).await,
        _ => {}
    }
    let timeout = options.value("--timeout").map_or(Ok(600), |text| {
        text.parse::<i64>().map_err(|_| {
            option_value_error("--timeout", &format!("{text:?} is not a valid integer."))
        })
    })?;
    health(client).await?;
    let reference = options.value("--project");
    let current_project = matches!(verb, "clear-graph" | "invalidate");
    if verb == "rebuild-crossrefs" {
        progress("Rebuilding cross-references (this may take a while)...\n");
    }
    let project = if reference.is_some() || current_project {
        client
            .resolve_project(cwd, reference)
            .await
            .map_err(|error| {
                if let Some(reference) = reference {
                    failure(&format!(
                        "Project not found: {}",
                        escape_terminal_text(reference)
                    ))
                } else {
                    failure(&error.message)
                }
            })?
    } else {
        None
    };
    let scope = project.as_deref();
    let query: Vec<_> = scope.into_iter().map(|id| ("project_id", id)).collect();
    match verb {
        "clear-graph" | "invalidate" => {
            if !options.has("--yes") && !options.has("-y") {
                confirm(verb == "clear-graph", scope.is_some()).await?;
            }
            if verb == "clear-graph" {
                clear(client, &query, scope).await
            } else {
                invalidate(client, &query).await
            }
        }
        "rebuild-graph" => {
            rebuild::run(
                client,
                query,
                reference,
                options.last_switch(&["--wait", "--no-wait"]) == Some("--wait"),
                timeout,
            )
            .await
        }
        _ => {
            let data = request(
                client,
                Method::POST,
                &["crossrefs", "rebuild"],
                &query,
                LONG,
                Some("Rebuild failed"),
            )
            .await?;
            Ok(super::stdout(format!(
                "Done: {} memories processed, {} crossrefs created\n",
                number(&data["memories_processed"], "?"),
                number(&data["crossrefs_created"], "?"),
            )))
        }
    }
}

async fn health(client: &OperatorClient) -> Result<(), OperatorOutput> {
    match client
        .request(Method::GET, &["api", "health"], &[], None, None)
        .await
    {
        Ok(reply) if reply.status == StatusCode::OK => Ok(()),
        Ok(reply) => Err(failure(&format!(
            "Daemon not running: HTTP {}",
            reply.status.as_u16()
        ))),
        Err(error) => Err(failure(&format!("Daemon not running: {}", error.message))),
    }
}

async fn confirm(clear: bool, scoped: bool) -> Result<(), OperatorOutput> {
    let question = match (clear, scoped) {
        (true, true) => "This will clear the knowledge graph for this project and requeue affected memories. Continue?",
        (true, false) => "No project detected. This will clear the knowledge graph for ALL projects and requeue affected memories. Continue?",
        (false, true) => "This will wipe and rebuild all memory indices for this project. Continue?",
        (false, false) => "No project detected. This will invalidate indices for ALL projects. Continue?",
    };
    let accepted = tokio::task::spawn_blocking(move || {
        let mut console = Console::stdin().map_err(|error| failure(&error.to_string()))?;
        console.confirm(question).map_err(OperatorOutput::from)
    })
    .await
    .map_err(|error| failure(&error.to_string()))??;
    if accepted {
        Ok(())
    } else {
        Err(OperatorOutput {
            exit: 1,
            stderr: "Aborted!\n".into(),
            ..OperatorOutput::default()
        })
    }
}

async fn clear(
    client: &OperatorClient,
    query: &[(&str, &str)],
    scope: Option<&str>,
) -> Result<OperatorOutput, OperatorOutput> {
    progress("Clearing knowledge graph...\n");
    let data = request(
        client,
        Method::POST,
        &["graph", "clear"],
        query,
        SHORT,
        Some("Clear failed"),
    )
    .await?;
    let scope = scope.map_or_else(|| "all projects".to_owned(), |id| format!("project {id}"));
    Ok(super::stdout(format!(
        "Knowledge graph cleared for {scope}.\n{}  Requeued: {} memories\nUse `gobby memory rebuild-graph` to repopulate immediately, or let the background worker refill it over time.\n",
        graph_counts(&data), number(&data["memories_marked_pending"], "0"),
    )))
}

async fn invalidate(
    client: &OperatorClient,
    query: &[(&str, &str)],
) -> Result<OperatorOutput, OperatorOutput> {
    progress("Clearing memory indices...\n");
    let data = request(
        client,
        Method::POST,
        &["invalidate"],
        query,
        SHORT,
        Some("Invalidate failed"),
    )
    .await?;
    let mut stdout = String::new();
    if data["graph_cleared"]
        .as_object()
        .is_some_and(|graph| !graph.is_empty())
        && data["graph_cleared"]["skipped"] != true
    {
        stdout.push_str(&graph_counts(&data["graph_cleared"]));
    }
    if data["vectors_cleared"] == true {
        stdout.push_str("  Vectors: cleared\n");
    }
    if !data["crossrefs_cleared"].is_null() {
        stdout.push_str(&format!(
            "  Crossrefs: {} deleted\n",
            number(&data["crossrefs_cleared"], "0")
        ));
    }
    stdout.push_str("Indices cleared. Rebuild started in background.\nCheck daemon logs for rebuild progress.\n");
    Ok(super::stdout(stdout))
}

fn graph_counts(graph: &Value) -> String {
    format!(
        "  Graph: {} memory nodes, {} orphaned entities\n",
        number(&graph["memories_deleted"], "0"),
        number(&graph["entities_deleted"], "0"),
    )
}

async fn reconcile(
    client: &OperatorClient,
    dry_run: bool,
) -> Result<OperatorOutput, OperatorOutput> {
    progress(if dry_run {
        "Dry-run: scanning memory stores...\n"
    } else {
        "Reconciling memory stores...\n"
    });
    let data = request(
        client,
        Method::POST,
        &["reconcile"],
        &[("dry_run", if dry_run { "true" } else { "false" })],
        LONG,
        None,
    )
    .await?;
    let qdrant = &data["qdrant"];
    let falkordb = &data["falkordb"];
    Ok(super::stdout(format!(
        "Hub memories: {}\nQdrant: {} orphans found, {} deleted\nFalkorDB: {} orphan memories, {} deleted; {} orphan entities cleaned\n{}",
        number(&data["storage_count"], "?"), number(&qdrant["orphans_found"], "0"),
        number(&qdrant["orphans_deleted"], "0"), number(&falkordb["orphan_memories_found"], "0"),
        number(&falkordb["orphan_memories_deleted"], "0"), number(&falkordb["orphan_entities_deleted"], "0"),
        if dry_run { "(dry run — no changes made)\n" } else { "" },
    )))
}

async fn reindex(client: &OperatorClient) -> Result<OperatorOutput, OperatorOutput> {
    progress("Reindexing memory embeddings...\n");
    let data = request(
        client,
        Method::POST,
        &["embeddings", "reindex"],
        &[],
        Duration::from_secs(300),
        None,
    )
    .await?;
    Ok(super::stdout(if data["success"] == true {
        format!(
            "Reindexed {}/{} memory embeddings.\n",
            number(&data["embeddings_generated"], "0"),
            number(&data["total_memories"], "0")
        )
    } else {
        format!(
            "Error: {}\n",
            escape_terminal_text(data["error"].as_str().unwrap_or("Unknown error"))
        )
    }))
}

async fn request(
    client: &OperatorClient,
    method: Method,
    suffix: &[&str],
    query: &[(&str, &str)],
    deadline: Duration,
    status_error: Option<&str>,
) -> Result<Value, OperatorOutput> {
    let mut path = vec!["api", "memories"];
    path.extend_from_slice(suffix);
    let reply = client
        .request_with_deadline(method, &path, query, None, None, deadline)
        .await
        .map_err(|error| unavailable(&error.message))?;
    if let Some(label) = status_error.filter(|_| !reply.status.is_success()) {
        return Err(failure(&format!(
            "{label} (HTTP {}): {}",
            reply.status.as_u16(),
            reply.text
        )));
    }
    reply.body.filter(Value::is_object).ok_or_else(|| {
        if status_error.is_some() {
            failure("Invalid response from daemon")
        } else {
            unavailable("Invalid response from daemon")
        }
    })
}

fn number(value: &Value, default: &str) -> String {
    value
        .as_number()
        .map_or_else(|| default.to_owned(), ToString::to_string)
}

fn progress(text: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}

fn unavailable(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stdout: format!(
            "Error: Could not reach daemon — is it running? ({})\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}
