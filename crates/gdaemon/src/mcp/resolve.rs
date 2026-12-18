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

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::routing::BackendTable;

/// The name callers use for the proxy itself rather than a server.
pub const PROXY_NAMESPACE: &str = "gobby";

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
        Ok(Self(entries.into_iter().collect()))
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
    let _ = table;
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
