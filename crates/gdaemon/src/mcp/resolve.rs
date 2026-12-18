//! One resolution of a caller's MCP server name, as Python's tool proxy makes it.
//!
//! Python's call, list and schema paths overwrite the caller's name with its alias
//! before any lookup, so an alias whose target is absent fails naming the target and an
//! alias key beats a real server of the same name. A name no native server answers is
//! left for the Proxy backend, which resolves it again; alias targets are never keys, so
//! that is idempotent. An external name, or a server id visible in the caller's project,
//! resolves through [`resolve_external`]. The REST call and schema routes check the
//! caller's name without aliases, and resolve nothing here.
//!
//! The proxy namespace is never resolved here (coordinator ruling 7932fd04): Python
//! resolves it to the first internal registry that owns the tool, and the native registry
//! holds only part of Python's internal tools, so it is forwarded as given and Python
//! decides. Once the native registry holds every internal server, the namespace resolves
//! natively in registry order.

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use uuid::Uuid;

use super::routing::{Backend, BackendTable, Dispatch};

/// The name callers use for the proxy itself rather than a server.
pub const PROXY_NAMESPACE: &str = "gobby";

/// Python's `SERVER_SUGGESTIONS`, entry for entry.
const BUNDLED_ALIASES: &str = include_str!("resolve/aliases.json");

/// Server-name aliases: each key names its target server. Targets are never keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AliasTable(BTreeMap<String, String>);

/// An alias table whose target `0` is also an alias, which a single hop cannot resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasError(pub String);

impl fmt::Display for AliasError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "alias target '{}' is itself an alias", self.0)
    }
}

impl std::error::Error for AliasError {}

impl AliasTable {
    /// A table of `(alias, target)` entries, refused when a target is also an alias.
    pub fn new(entries: impl IntoIterator<Item = (String, String)>) -> Result<Self, AliasError> {
        let table: BTreeMap<String, String> = entries.into_iter().collect();
        match table.values().find(|target| table.contains_key(*target)) {
            Some(target) => Err(AliasError(target.clone())),
            None => Ok(Self(table)),
        }
    }

    /// The bundled table, ported from Python's tool proxy.
    pub fn bundled() -> Self {
        let entries: BTreeMap<String, String> =
            serde_json::from_str(BUNDLED_ALIASES).expect("the bundled alias table is JSON");
        Self::new(entries).expect("the bundled alias table is single-hop")
    }

    /// The server `name` is an alias of.
    pub fn target(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Every `(alias, target)` entry in alias order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(alias, target)| (alias.as_str(), target.as_str()))
    }
}

/// A caller's server name and the server it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The name the caller gave.
    pub raw: String,
    /// The server the call is routed, checked and dispatched under.
    pub server: String,
}

/// Resolves the caller's `server` through `table`'s aliases.
pub fn resolve(table: &BackendTable, server: &str) -> Resolved {
    Resolved {
        raw: server.to_owned(),
        server: table.aliases().target(server).unwrap_or(server).to_owned(),
    }
}

/// The server a gateway route serves `server`/`tool` under: the resolved server when it
/// keys a Native entry, and otherwise the caller's name as given, which the Proxy backend
/// resolves itself.
pub fn routed(table: &BackendTable, server: &str, tool: &str) -> String {
    let resolved = resolve(table, server);
    match table.backend(&resolved.server, tool) {
        Backend::Native => resolved.server,
        Backend::Compare | Backend::Proxy => resolved.raw,
    }
}

/// How a route dispatches the caller's `server`/`tool`. A route that `resolves` aliases
/// leaves the [`routed`] name in `server` and selects by the alias target, so an entry
/// keyed by an alias is never selected; any other route selects the name as given.
pub fn select(table: &BackendTable, server: &mut String, tool: &str, resolves: bool) -> Dispatch {
    if !resolves {
        return table.dispatch(server, tool);
    }
    *server = routed(table, server, tool);
    table.resolved_dispatch(server, tool)
}

/// One external server config a caller's name resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct External {
    /// The config's id, which a dispatch pins.
    pub id: Uuid,
    /// The config's server name.
    pub name: String,
}

/// The external server config `name` names in `project`: a config of that name, ignoring
/// case, the project's shadowing the global one, or else the config whose id `name` is,
/// when it is the project's or global. Disabled configs resolve, as Python's manager holds
/// them.
pub async fn resolve_external(pool: &Pool, project: Uuid, name: &str) -> Result<Option<External>> {
    let connection = pool.get().await?;
    let named = connection
        .query_opt(
            "SELECT id, name FROM mcp_servers
             WHERE lower(name) = lower($3) AND project_id IN ($1, $2::text::uuid)
             ORDER BY (project_id = $1) DESC, name COLLATE \"C\", id LIMIT 1",
            &[&project, &GLOBAL_PROJECT_ID, &name],
        )
        .await
        .context("resolve an external MCP server name")?;
    let row = match named {
        Some(row) => Some(row),
        // Python matches an id as the config's own id text: the hyphenated lowercase form.
        None => match Uuid::parse_str(name) {
            Ok(id) if id.to_string() == name => connection
                .query_opt(
                    "SELECT id, name FROM mcp_servers
                     WHERE id = $3 AND project_id IN ($1, $2::text::uuid)",
                    &[&project, &GLOBAL_PROJECT_ID, &id],
                )
                .await
                .context("resolve an external MCP server id")?,
            _ => None,
        },
    };
    Ok(row.map(|row| External {
        id: row.get("id"),
        name: row.get("name"),
    }))
}
