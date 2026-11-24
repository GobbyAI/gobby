//! The per-tool backend table. Every registered server:tool has a compiled
//! backend; the compiled default puts every tool on Proxy with no policy bound.
//! A tool with no entry resolves to Proxy, and a Compare entry dispatches as
//! Proxy until GW-2 binds Compare. No Native entry can exist without a bound
//! `PreDispatch`.

use std::fmt;
use std::sync::Arc;

use gobby_core::mcp::ToolRegistry;

use super::dispatch::PreDispatch;

/// A tool's compiled backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Dispatched in-process through the composed registry, behind the policy pass.
    Native,
    /// Both legs; dispatched as Proxy until GW-2 binds Compare.
    Compare,
    /// Relayed to Python's `/mcp`.
    Proxy,
}

/// A public `server:tool` name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolKey {
    pub server: String,
    pub tool: String,
}

impl ToolKey {
    pub fn new(server: impl Into<String>, tool: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            tool: tool.into(),
        }
    }
}

/// How one call is dispatched.
#[derive(Clone)]
pub enum Dispatch {
    /// In-process, after one pass of the bound policy.
    Native(Arc<dyn PreDispatch>),
    /// Relayed to Python's `/mcp`.
    Proxy,
}

/// Why a backend table could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingError {
    /// A Native entry was given and no `PreDispatch` is bound.
    NativeWithoutPolicy { server: String, tool: String },
}

impl fmt::Display for RoutingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NativeWithoutPolicy { server, tool } => write!(
                f,
                "{server}:{tool} is compiled Native but no PreDispatch is bound"
            ),
        }
    }
}

impl std::error::Error for RoutingError {}

/// Each server:tool's compiled backend, with the policy Native entries use.
pub struct BackendTable {}

impl BackendTable {
    /// Builds the table from explicit entries. Fails with `NativeWithoutPolicy`
    /// when any entry is Native and `policy` is none.
    pub fn new(
        entries: impl IntoIterator<Item = (ToolKey, Backend)>,
        policy: Option<Arc<dyn PreDispatch>>,
    ) -> Result<Self, RoutingError> {
        // Red stub: plan commit 12 builds the table.
        let _ = (entries.into_iter(), policy);
        Ok(Self {})
    }

    /// The compiled default: every tool `registry` composes, on Proxy, with no
    /// policy bound.
    pub fn compiled_default(registry: &ToolRegistry) -> Self {
        // Red stub: plan commit 12 builds the table.
        let _ = registry;
        Self {}
    }

    /// The compiled backend of `server:tool`; a tool with no entry is Proxy.
    pub fn backend(&self, server: &str, tool: &str) -> Backend {
        // Red stub: plan commit 12 reads the table.
        let _ = (server, tool);
        Backend::Proxy
    }

    /// How a call to `server:tool` is dispatched: Native with the bound
    /// policy, or Proxy for a Proxy, Compare or missing entry.
    pub fn dispatch(&self, server: &str, tool: &str) -> Dispatch {
        // Red stub: plan commit 12 reads the table.
        let _ = (server, tool);
        Dispatch::Proxy
    }

    /// Every entry in server:tool order.
    pub fn entries(&self) -> impl Iterator<Item = (&ToolKey, Backend)> {
        // Red stub: plan commit 12 reads the table.
        std::iter::empty()
    }
}
