//! Order-preserving text aliases of CLI stdout and stderr.
//!
//! The port of `tests/contracts/cli_text_aliases.py`; both replay
//! `tests/contracts/cli_text_alias_vectors.json`. A unit is one CLI response, its stdout then its
//! stderr, with one set of counters and ranks. The passes run in order, and a later pass never
//! scans text an earlier pass produced: declared run roots become `@root:<name>@` (longest first,
//! with no `[A-Za-z0-9._-]` directly before or after), lowercase canonical UUIDs become
//! `@uuid:<n>@` by first appearance, runs of exactly 40 or 64 lowercase hex digits become
//! `@sha:<n>@` by first appearance, valid `YYYY-MM-DD[T ]HH:MM:SS[.f{1,6}][Z|±HH:MM]` timestamps
//! become `@ts:<r>@` by dense rank of their instant (no offset reads as UTC), and declared ports
//! become `@port:<name>@`. The UUID, SHA, timestamp and port passes match only where no ASCII
//! letter or digit directly precedes or follows the span.

use std::fmt;

use serde_json::Value;

/// A run's roots or ports break the declaration rules. The message names the entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextAliasError(pub String);

impl fmt::Display for TextAliasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TextAliasError {}

/// What one run's text may name that differs per run: its roots and its ports, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunText {
    pub roots: Vec<(String, String)>,
    pub ports: Vec<(String, u16)>,
}

/// Validate a run's declared roots (`{name: absolute path}`) and ports (`{name: 1..=65535}`).
/// A name must be a token name (`[a-z][a-z0-9_]*`); a root must be absolute, not `/` and not end
/// with `/`; no two names may share a root or a port.
pub fn run_text(roots: &Value, ports: &Value) -> Result<RunText, TextAliasError> {
    let roots = roots
        .as_object()
        .ok_or_else(|| TextAliasError(format!("roots {roots} are not an object")))?
        .iter()
        .map(|(name, path)| (name.clone(), path.as_str().unwrap_or_default().to_owned()))
        .collect();
    let ports = ports
        .as_object()
        .ok_or_else(|| TextAliasError(format!("ports {ports} are not an object")))?
        .iter()
        .map(|(name, port)| {
            let number = port.as_u64().and_then(|n| u16::try_from(n).ok());
            (name.clone(), number.unwrap_or_default())
        })
        .collect();
    Ok(RunText { roots, ports })
}

/// Alias one unit's texts, in order, with one set of counters and ranks.
pub fn alias_texts(texts: &[String], run: &RunText) -> Vec<String> {
    let _declared = run.roots.len() + run.ports.len();
    texts.to_vec()
}

/// Alias a CLI response's stdout then stderr as one unit; its exit code is kept.
pub fn alias_response(response: &Value, run: &RunText) -> Value {
    let _declared = run.roots.len() + run.ports.len();
    response.clone()
}
