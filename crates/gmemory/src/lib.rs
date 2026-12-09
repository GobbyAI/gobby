//! Native memory route family.

mod config;
pub mod graph;
mod http;
pub mod mcp;
mod model;
pub mod search;
pub mod session_reads;
mod store;
mod write;

use std::sync::{Arc, OnceLock};

use axum::{
    Router,
    http::{Method, request::Parts},
};
use gobby_core::{
    admission::{Admission, Caller},
    family::{
        FamilyContext,
        lifecycle::{Activation, FamilyMode, HookError},
    },
    route_family::{BoxFut, RouteFamily},
};
use store::MemoryStore;

/// Memory's lifecycle supplies the store after the front door builds its router.
pub struct MemoryFamily {
    state: OnceLock<Arc<OnceLock<MemoryStore>>>,
    records_bound: bool,
}

/// The memory family registered with the front door.
pub static MEMORY: MemoryFamily = MemoryFamily {
    state: OnceLock::new(),
    records_bound: false,
};

/// Failure from the isolated restore fixture entry point.
#[doc(hidden)]
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RestoreFixtureError {
    /// The fixture or its restore store is unavailable.
    #[error("memory restore fixture unavailable")]
    Unavailable,
    /// The restore transaction rolled back.
    #[error("memory restore failed")]
    Failed,
}

impl MemoryFamily {
    /// Bind the record handlers for an isolated contract fixture that supplies admission.
    #[doc(hidden)]
    pub fn record_fixture() -> Self {
        Self {
            state: OnceLock::new(),
            records_bound: true,
        }
    }

    /// Invoke the shared restore transaction using validated backup records.
    #[doc(hidden)]
    pub async fn restore_upsert_fixture(
        &self,
        records: &[serde_json::Value],
    ) -> Result<usize, RestoreFixtureError> {
        let store = self
            .state()
            .get()
            .filter(|_| self.records_bound)
            .ok_or(RestoreFixtureError::Unavailable)?;
        store.restore_records(records).await.map_err(|error| {
            log::error!("Memory restore failed: {error}");
            RestoreFixtureError::Failed
        })
    }

    /// Invoke an isolated plain read using a pre-resolved project.
    #[doc(hidden)]
    pub async fn read_tool_fixture(
        &self,
        tool: &str,
        project_id: &str,
        arguments: serde_json::Value,
    ) -> Option<serde_json::Value> {
        use mcp::read_requests::ReadTool;
        let tool = match tool {
            "list_memories" => ReadTool::List,
            "search_memories" => ReadTool::Search,
            "memory_stats" => ReadTool::Stats,
            _ => return None,
        };
        let store = self.state().get().filter(|_| self.records_bound)?;
        Some(mcp::reads::invoke(store, tool, project_id, arguments).await)
    }

    /// Invoke an isolated write tool for a verified caller context.
    #[doc(hidden)]
    pub async fn write_tool_fixture(
        &self,
        tool: &str,
        context: &gobby_core::mcp::ToolContext,
        arguments: serde_json::Value,
    ) -> Option<serde_json::Value> {
        use mcp::write_tools::WriteTool;
        let tool = match tool {
            "create_memory" => WriteTool::Create,
            "update_memory" => WriteTool::Update,
            "delete_memory" => WriteTool::Delete,
            "restore_memory" => WriteTool::Restore,
            "promote_memory_to_global" => WriteTool::Promote,
            "demote_memory_from_global" => WriteTool::Demote,
            "move_memory" => WriteTool::Move,
            _ => return None,
        };
        let store = self.state().get().filter(|_| self.records_bound)?;
        Some(mcp::write_tools::invoke(store, tool, context, arguments).await)
    }

    fn state(&self) -> &Arc<OnceLock<MemoryStore>> {
        self.state.get_or_init(|| Arc::new(OnceLock::new()))
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for MemoryFamily {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[http::PREFIX]
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.records_bound
            && self.state().get().is_some()
            && matches!(
                parts.extensions.get::<Admission>(),
                Some(Admission::Admitted(Caller::BreakGlass))
            )
            && parts.method == Method::GET
            && http::record_request(&parts.uri)
    }

    fn router(&self) -> Router<S> {
        if self.records_bound {
            http::router(Arc::clone(self.state()))
        } else {
            Router::new()
        }
    }

    fn start<'a>(&'a self, context: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            if let Some(pool) = context.serve_pool() {
                self.state()
                    .get_or_init(|| MemoryStore::new(pool, context.clone()));
            }
            Ok(())
        })
    }

    fn activate<'a>(
        &'a self,
        activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            if let Some(store) = self.state().get() {
                store.set_compare(activation.mode() == FamilyMode::Compare);
            }
            Ok(())
        })
    }
}
