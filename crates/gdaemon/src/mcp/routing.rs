//! The per-tool backend table. Every registered server:tool has a compiled
//! backend; the compiled default puts every tool on Proxy with no policy bound.
//! A tool with no entry resolves to Proxy, and a Compare entry dispatches as
//! Proxy while Compare has no binding. No Native entry can exist without a
//! bound `PreDispatch`.
//!
//! Entries are per tool, so a server's entries never prove that it has no
//! other tools: a tool Python serves with no registry definition has no entry.
//! A server is wholly Native only when the table is told so.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use gobby_core::mcp::ToolRegistry;

use super::dispatch::PreDispatch;

/// A tool's compiled backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Dispatched in-process through the composed registry, behind the policy pass.
    Native,
    /// Both legs; dispatched as Proxy while Compare has no binding.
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

/// Each server:tool's compiled backend, with the policy Native entries use and
/// the servers declared wholly Native.
/// The policy is present whenever any entry is Native; `new` enforces that.
pub struct BackendTable {
    entries: BTreeMap<ToolKey, Backend>,
    policy: Option<Arc<dyn PreDispatch>>,
    wholly_native: BTreeSet<String>,
}

impl BackendTable {
    /// Builds the table from explicit entries; a later entry for the same
    /// server:tool replaces an earlier one. Fails with `NativeWithoutPolicy`,
    /// naming the first Native entry in server:tool order, when any resulting
    /// entry is Native and `policy` is none.
    pub fn new(
        entries: impl IntoIterator<Item = (ToolKey, Backend)>,
        policy: Option<Arc<dyn PreDispatch>>,
    ) -> Result<Self, RoutingError> {
        let entries: BTreeMap<ToolKey, Backend> = entries.into_iter().collect();
        if policy.is_none()
            && let Some((key, _)) = entries
                .iter()
                .find(|(_, backend)| **backend == Backend::Native)
        {
            return Err(RoutingError::NativeWithoutPolicy {
                server: key.server.clone(),
                tool: key.tool.clone(),
            });
        }
        Ok(Self {
            entries,
            policy,
            wholly_native: BTreeSet::new(),
        })
    }

    /// Declares `server` wholly Native: every tool Python serves on it is a
    /// registry tool with a Native entry.
    pub fn declare_wholly_native(mut self, server: impl Into<String>) -> Self {
        self.wholly_native.insert(server.into());
        self
    }

    /// Whether `server` was declared wholly Native.
    pub fn wholly_native(&self, server: &str) -> bool {
        self.wholly_native.contains(server)
    }

    /// The compiled default: every tool `registry` composes, on Proxy, with no
    /// policy bound.
    pub fn compiled_default(registry: &ToolRegistry) -> Self {
        let entries = registry
            .servers()
            .flat_map(|(server, _)| {
                registry
                    .tools(server)
                    .map(move |tool| (ToolKey::new(server, tool.name()), Backend::Proxy))
            })
            .collect();
        Self {
            entries,
            policy: None,
            wholly_native: BTreeSet::new(),
        }
    }

    /// The compiled backend of `server:tool`; a tool with no entry is Proxy.
    pub fn backend(&self, server: &str, tool: &str) -> Backend {
        self.entries
            .get(&ToolKey::new(server, tool))
            .copied()
            .unwrap_or(Backend::Proxy)
    }

    /// How a call to `server:tool` is dispatched: Native with the bound
    /// policy, or Proxy for a Proxy, Compare or missing entry.
    pub fn dispatch(&self, server: &str, tool: &str) -> Dispatch {
        match (self.backend(server, tool), &self.policy) {
            (Backend::Native, Some(policy)) => Dispatch::Native(Arc::clone(policy)),
            // `new` refuses a Native entry without a policy, and Compare
            // dispatches as Proxy while it has no binding.
            _ => Dispatch::Proxy,
        }
    }

    /// Every entry in server:tool order.
    pub fn entries(&self) -> impl Iterator<Item = (&ToolKey, Backend)> {
        self.entries.iter().map(|(key, backend)| (key, *backend))
    }
}
