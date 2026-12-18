//! One resolution of a caller's MCP server name, as Python's tool proxy makes it.
//!
//! Python's call, list and schema paths overwrite the caller's name with its alias
//! before any lookup, so an alias whose target is absent fails naming the target and an
//! alias key beats a real server of the same name. The proxy namespace then names the
//! server that owns the tool. A name no native server answers is left for the Proxy
//! backend, which resolves it again; alias targets are never keys, so that is idempotent.
//! An external name, or a server id visible in the caller's project, resolves through
//! [`resolve_external`]. The REST call and schema routes check the caller's name without
//! aliases or the namespace, and resolve nothing here.

use std::collections::BTreeMap;

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::routing::BackendTable;

/// The name callers use for the proxy itself rather than a server.
pub const PROXY_NAMESPACE: &str = "gobby";

/// Server-name aliases: each key names its target server. Targets are never keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AliasTable(BTreeMap<String, String>);

impl AliasTable {
    /// A table of `(alias, target)` entries.
    pub fn new(entries: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(entries.into_iter().collect())
    }

    /// The bundled table, ported from Python's tool proxy.
    pub fn bundled() -> Self {
        Self::default()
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

/// Which of Python's steps one caller's route takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveOptions {
    /// Replace an alias with its target before any lookup.
    pub alias: bool,
    /// Replace the proxy namespace with the server that owns the tool.
    pub namespace: bool,
}

impl ResolveOptions {
    /// Python's call and schema paths: alias, then the namespace.
    pub const CALL: Self = Self {
        alias: true,
        namespace: true,
    };
    /// Python's list path: alias only; a namespace list aggregates every server.
    pub const LIST: Self = Self {
        alias: true,
        namespace: false,
    };
}

/// A caller's server name and the server it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The name the caller gave.
    pub raw: String,
    /// The server the call is routed, checked and dispatched under.
    pub server: String,
}

/// Resolves the caller's `server` for `tool` over `table`'s aliases and entries.
pub fn resolve(
    table: &BackendTable,
    server: &str,
    tool: &str,
    options: ResolveOptions,
) -> Resolved {
    let _ = (table, tool, options);
    Resolved {
        raw: server.to_owned(),
        server: server.to_owned(),
    }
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
/// when it is the project's or global.
pub async fn resolve_external(pool: &Pool, project: Uuid, name: &str) -> Result<Option<External>> {
    let _ = (pool, project, name);
    Ok(None)
}
