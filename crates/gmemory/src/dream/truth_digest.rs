//! The current platform facts the dream planner judges memories against.
//!
//! Python `memory/dream/truth_digest.py`. The facts never come from memory rows, which are
//! what the planner is judging.

use std::sync::LazyLock;

use regex::Regex;

const MAX_CHARS: usize = 2000;
const TRUNCATED: &str = "\n... [truncated]";

/// `_CANONICAL_FACTS` (truth_digest.py:23-35).
const FACTS: &str = concat!(
    "- Hub database: PostgreSQL. The daemon stores tasks, sessions, memories, rules, and ",
    "workflows in a PostgreSQL hub. PostgreSQL is the only supported hub database.\n",
    "- Knowledge graph backend: FalkorDB. Neo4j is retired and no longer used.\n",
    "- Vector store: Qdrant backs embedding-based memory recall; the FalkorDB graph backs the ",
    "entity/relationship knowledge graph.\n",
    "- Tooling uses context-aware MCP discovery: call leased known tools directly, fetch schemas ",
    "directly for known unleased tools, list tools for unknown names, and list servers only for ",
    "unknown-server or registry inspection.\n",
    "- Gobby is a local-first daemon; sessions persist across restarts and context compactions, ",
    "and stores PostgreSQL-authoritative task state with JSONL backups.",
);

/// `_SECRET_PATTERN` (truth_digest.py:46-48).
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(password|secret|token|api[_-]?key|database_url|dsn|credential|private)")
        .expect("secret pattern")
});

/// Render the platform truth digest for a hub daemon listening on `bind_host:daemon_port`.
/// A host that is blank or looks like a secret is left out.
pub fn current_truth_digest(daemon_port: u16, bind_host: &str) -> String {
    let mut digest = format!("{FACTS}\n- Hub backend: postgres\n- Daemon HTTP port: {daemon_port}");
    let host = bind_host.trim();
    if !host.is_empty() && !SECRET.is_match(host) {
        digest.push_str("\n- Daemon bind host: ");
        digest.push_str(host);
    }
    if digest.chars().count() > MAX_CHARS {
        digest = digest
            .chars()
            .take(MAX_CHARS - TRUNCATED.len())
            .chain(TRUNCATED.chars())
            .collect();
    }
    digest
}
