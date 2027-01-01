//! Native memory route family.

pub mod background;
mod backup;
mod config;
pub mod dream;
#[path = "http/dream.rs"]
mod dream_http;
#[cfg(test)]
mod fence_tests;
pub mod graph;
mod http;
pub mod mark_due;
pub mod mcp;
mod model;
mod projection_repair;
pub use projection_repair::refill_pending_vectors;
pub mod rebuild_seam;
pub mod search;
pub mod serve_handles;
pub mod session_reads;
mod store;
mod write;

pub use backup::{BackupFileError, MemoryRestoreError, PreparedMemoryRestore, backup_to_path};
pub use mcp::write_tools::BeforeMemoryWrite;

use std::sync::{Arc, OnceLock};

use axum::{
    Router,
    http::{Method, request::Parts},
};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::{
    admission::{Admission, BrowserScope, ObjectScope},
    family::{
        FamilyContext, LeaseState,
        lifecycle::{Activation, FamilyMode, HookError, StopFailure, StopMode},
    },
    mcp::{ToolContext, ToolError},
    route_family::{BoxFut, RouteFamily, boxed},
};
use projection_repair::Gate;
use serde_json::Value;
use store::MemoryStore;

/// Memory's lifecycle supplies the store after the front door builds its router.
pub struct MemoryFamily {
    state: OnceLock<Arc<OnceLock<MemoryStore>>>,
    maintenance: OnceLock<graph::MaintenanceBinding>,
    dream: OnceLock<dream::service::DreamBinding>,
    backup_fixture: Option<mcp::backup_tools::Manager>,
    startup_directory: Option<std::path::PathBuf>,
    records: Records,
    gate: OnceLock<Arc<OnceLock<Gate>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Records {
    Dormant,
    Fixture,
    Serve { http_native: bool },
}

/// The memory family registered with the front door.
pub static MEMORY: MemoryFamily = MemoryFamily::with_records(Records::Dormant);

/// A trusted policy selection for one canonical Memory write.
#[derive(Clone, Copy)]
pub enum MemoryWritePolicy {
    /// Apply the compiled policy for the caller.
    Compiled,
    /// Limit a verified session or agent to its project's write reach.
    Restrict,
    /// Permit eligible writes to the caller's project and already-global rows.
    VisibleGlobal,
}

impl MemoryWritePolicy {
    /// Select the policy for an eligible tool after the gateway verifies the decision.
    pub fn visible_global_for(tool: &str) -> Option<Self> {
        mcp::write_tools::WriteTool::from_name(tool)
            .filter(|tool| tool.supports_visible_global())
            .map(|_| Self::VisibleGlobal)
    }
}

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

/// Failure from an isolated JSONL backup or restore fixture.
#[doc(hidden)]
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum BackupFixtureError {
    /// The fixture is unavailable.
    #[error("memory backup fixture unavailable")]
    Unavailable,
    /// The file operation or restore transaction failed.
    #[error("memory backup operation failed")]
    Failed,
}

impl MemoryFamily {
    /// Whether this canonical tool name identifies a Memory write operation.
    pub fn is_write_tool(tool: &str) -> bool {
        mcp::write_tools::WriteTool::from_name(tool).is_some()
    }

    /// Bind the dream service to routers already constructed for this family.
    pub fn bind_dream_http<P: dream::DreamPlanner + Send + 'static>(
        &self,
        service: Arc<dream::MemoryDreamService<P>>,
    ) -> bool {
        self.dream_binding().set(service).is_ok()
    }

    /// Return shadow eligibility for a recognized dream selector.
    pub fn dream_tool_read_only(tool: &str) -> Option<bool> {
        mcp::dream_tools::DreamTool::from_name(tool).map(mcp::dream_tools::DreamTool::read_only)
    }

    /// Invoke a dream selector with the context supplied by the MCP gateway.
    pub async fn dispatch_dream_tool(
        &self,
        tool: &str,
        context: &ToolContext,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        let closed = dream::service::DreamBinding::default();
        let binding = if self.admits_dreams() {
            self.dream_binding()
        } else {
            &closed
        };
        mcp::dream_tools::dispatch(binding, tool, context, arguments).await
    }

    /// Run the nightly dream and interrupt the admitted run when cron requests a stop.
    pub async fn run_nightly_dream(
        &self,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> Result<String, dream::NightlyDreamError> {
        // Before this spawn's reconcile a run could join one that its dead owner left active.
        let service = self
            .dream_binding()
            .get()
            .filter(|_| self.admits_dreams())
            .ok_or_else(|| {
                dream::NightlyDreamError::Failed(dream::service::UNAVAILABLE.to_owned())
            })?;
        Arc::clone(service).run_nightly(stop).await
    }

    /// The one gate for dream routes, tools and nightly runs: a bound service and this spawn's
    /// recovery.
    fn admits_dreams(&self) -> bool {
        let admits = if self.serves_native_http() {
            Gate::admits_served_dreams
        } else {
            Gate::admits_dreams
        };
        self.dream_binding().get().is_some() && self.gate().get().is_some_and(admits)
    }

    #[doc(hidden)]
    pub fn dream_http_fixture<P: dream::DreamPlanner + Send + 'static>(
        service: Option<Arc<dream::MemoryDreamService<P>>>,
    ) -> Router {
        let family = Self::record_fixture();
        if let Some(service) = service {
            family.bind_dream_http(service);
        }
        <Self as RouteFamily<()>>::router(&family)
    }

    fn dream_binding(&self) -> &dream::service::DreamBinding {
        self.dream.get_or_init(Arc::default)
    }

    /// Bind the record handlers for an isolated contract fixture that supplies admission.
    #[doc(hidden)]
    pub fn record_fixture() -> Self {
        Self::with_records(Records::Fixture)
    }

    /// A process-owned records family. Gateway and HTTP selection are independent.
    pub fn serve_records(http_native: bool) -> Self {
        Self {
            startup_directory: std::env::current_dir().ok(),
            ..Self::with_records(Records::Serve { http_native })
        }
    }

    /// Whether the serve composition selected native Memory HTTP.
    pub fn serves_native_http(&self) -> bool {
        matches!(self.records, Records::Serve { http_native: true })
    }

    const fn with_records(records: Records) -> Self {
        Self {
            state: OnceLock::new(),
            maintenance: OnceLock::new(),
            dream: OnceLock::new(),
            backup_fixture: None,
            startup_directory: None,
            records,
            gate: OnceLock::new(),
        }
    }

    /// Supply pre-resolved paths and a verified backup project to an isolated fixture.
    #[doc(hidden)]
    pub fn with_backup_tool_fixture(
        mut self,
        enabled: bool,
        backup_target: std::path::PathBuf,
        restore_source: std::path::PathBuf,
        backup_project: uuid::Uuid,
    ) -> Self {
        self.backup_fixture = Some(mcp::backup_tools::Manager {
            enabled,
            backup_target,
            restore_source,
            backup_project,
        });
        self
    }

    /// Resolve a default target from explicit test-owned daemon paths.
    #[doc(hidden)]
    pub fn default_backup_path_fixture(
        daemon_home: &std::path::Path,
        daemon_working_directory: &std::path::Path,
        project: Option<uuid::Uuid>,
    ) -> Result<std::path::PathBuf, BackupFixtureError> {
        Ok(backup::default_backup_path(
            daemon_home,
            daemon_working_directory,
            project,
        ))
    }

    /// Export to a private test file, with a test-owned page boundary.
    #[doc(hidden)]
    pub async fn backup_file_fixture(
        &self,
        path: &std::path::Path,
        project: Option<&str>,
        after_first_page: impl std::future::Future<Output = ()> + Send,
    ) -> Result<usize, BackupFixtureError> {
        let store = self.record_store().ok_or(BackupFixtureError::Unavailable)?;
        backup::export(store.pool(), path, project, after_first_page)
            .await
            .map_err(|_| BackupFixtureError::Failed)
    }

    /// Restore a private test file through the isolated fixture.
    #[doc(hidden)]
    pub async fn restore_file_fixture(
        &self,
        path: &std::path::Path,
    ) -> Result<usize, BackupFixtureError> {
        let state = self.state();
        if self.record_store().is_none() {
            return Err(BackupFixtureError::Unavailable);
        }
        backup::restore(Arc::clone(state), path)
            .await
            .map_err(|_| BackupFixtureError::Failed)
    }

    /// Invoke the shared restore transaction using validated backup records.
    #[doc(hidden)]
    pub async fn restore_upsert_fixture(
        &self,
        records: &[serde_json::Value],
    ) -> Result<usize, RestoreFixtureError> {
        let store = self
            .record_store()
            .ok_or(RestoreFixtureError::Unavailable)?;
        store.restore_records(records).await.map_err(|error| {
            tracing::error!(
                error_class = mcp::surface::class(&error),
                "Memory restore failed"
            );
            RestoreFixtureError::Failed
        })
    }

    /// Invoke an isolated plain read with a project required for list and search.
    #[doc(hidden)]
    pub async fn read_tool_fixture(
        &self,
        tool: &str,
        project_id: Option<&str>,
        arguments: serde_json::Value,
    ) -> Option<serde_json::Value> {
        use mcp::read_requests::ReadTool;
        let store = self.record_store()?;
        if tool == mcp::review_tools::LIST_CHECK_KEYS {
            let project = project_id?;
            return Some(
                boxed(|| mcp::review_tools::list_check_keys(store, project, arguments)).await,
            );
        }
        if tool == mcp::review_tools::RECALL_BY_CLASS {
            let project = project_id?;
            return Some(
                boxed(|| mcp::review_tools::recall_by_class(store, project, &arguments)).await,
            );
        }
        if tool == mcp::review_files::RECALL_FOR_FILES {
            let project = project_id?;
            return Some(
                boxed(|| mcp::review_files::recall_for_files(store, project, &arguments)).await,
            );
        }
        if tool == mcp::review_context::RECALL_CONTEXT {
            let project = project_id?;
            return Some(
                boxed(|| mcp::review_context::recall_context(store, project, &arguments)).await,
            );
        }
        let tool = match tool {
            "list_memories" => ReadTool::List,
            "search_memories" => ReadTool::Search,
            "memory_stats" => ReadTool::Stats,
            _ => return None,
        };
        boxed(|| mcp::reads::invoke(store, tool, project_id, arguments)).await
    }

    /// Serve memory cross-references within the caller's verified scope.
    pub async fn dispatch_related_memories(
        &self,
        context: &ToolContext,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        let denied = || ToolError::Failed {
            code: "FORBIDDEN".into(),
            message: "Memory cross-references require the caller's verified project".into(),
        };
        let scope = mcp::scope::ToolScope::of(context).map_err(|_| denied())?;
        let confined_context;
        let context = if scope.confined {
            let project = scope.current_project.ok_or_else(denied)?;
            confined_context = ToolContext {
                project_id: Some(project.to_string()),
                ..context.clone()
            };
            &confined_context
        } else {
            if let Some(project) = context.project_id.as_deref() {
                uuid::Uuid::parse_str(project).map_err(|_| denied())?;
            }
            context
        };
        let store = self.mcp_record_store()?;
        mcp::mem2_tools::Mem2Tools::new(store.family_context().clone())
            .invoke("get_related_memories", context, arguments)
            .await
    }

    /// Invoke an isolated write tool for a verified caller context.
    #[doc(hidden)]
    pub async fn write_tool_fixture(
        &self,
        tool: &str,
        context: &gobby_core::mcp::ToolContext,
        arguments: serde_json::Value,
    ) -> Option<serde_json::Value> {
        let store = self.record_store()?;
        if tool == mcp::review_record::RECORD_LESSON {
            return Some(
                boxed(|| mcp::review_record::record_lesson(store, context, &arguments)).await,
            );
        }
        if tool == mcp::review_retire::RETIRE_LESSON {
            return Some(
                boxed(|| mcp::review_retire::retire_lesson(store, context, &arguments)).await,
            );
        }
        if tool == mcp::surface::SURFACE_MEMORIES {
            return Some(
                boxed(|| mcp::surface::surface_memories(store, context, &arguments)).await,
            );
        }
        if tool == mcp::get::GET_MEMORY {
            return Some(boxed(|| mcp::get::get_memory(store, context, arguments)).await);
        }
        if tool == mcp::review_closure::REVIEW_TASK_MEMORIES {
            return Some(
                boxed(|| mcp::review_closure::review_task_memories(store, context, &arguments))
                    .await,
            );
        }
        if let Some(tool) = mcp::backup_tools::BackupTool::from_name(tool) {
            let response = if matches!(self.records, Records::Serve { .. }) {
                boxed(|| {
                    tool.serve(
                        self.state(),
                        store,
                        context,
                        arguments,
                        self.startup_directory.as_deref(),
                    )
                })
                .await
            } else {
                boxed(|| tool.invoke(self.backup_fixture.as_ref(), self.state(), store, arguments))
                    .await
            };
            return Some(response);
        }
        self.write_tool_with_policy(tool, context, arguments, MemoryWritePolicy::Compiled)
            .await
    }

    /// Run a recognized write with a scope decision for this exact canonical invocation.
    pub async fn write_tool_with_policy(
        &self,
        tool: &str,
        context: &gobby_core::mcp::ToolContext,
        arguments: serde_json::Value,
        policy: MemoryWritePolicy,
    ) -> Option<serde_json::Value> {
        self.write_tool_before_effect(tool, context, arguments, policy, None)
            .await
    }

    /// Run the same checked write, naming its resolved target before any effect.
    pub async fn write_tool_before_effect(
        &self,
        tool: &str,
        context: &gobby_core::mcp::ToolContext,
        arguments: serde_json::Value,
        policy: MemoryWritePolicy,
        before_write: Option<&BeforeMemoryWrite<'_>>,
    ) -> Option<serde_json::Value> {
        let tool = mcp::write_tools::WriteTool::from_name(tool)?;
        let store = self.record_store()?;
        Some(
            boxed(|| {
                mcp::write_tools::invoke(store, tool, context, arguments, policy, before_write)
            })
            .await,
        )
    }

    /// Resolve a memory reference in an isolated record fixture.
    #[doc(hidden)]
    pub async fn resolve_memory_fixture(
        &self,
        reference: &str,
        project: Option<&str>,
    ) -> Option<serde_json::Value> {
        use mcp::id_resolution::{IdResolution, ambiguity_message, resolve};
        use serde_json::json;

        let store = self.record_store()?;
        let result = resolve(store, reference, project).await;
        Some(match result {
            Ok(IdResolution::Found(id)) => json!({"success":true,"id":id.to_string()}),
            Ok(IdResolution::Missing) => {
                json!({"success":false,"error":format!("Memory {reference} not found")})
            }
            Ok(IdResolution::Ambiguous(ids)) => {
                json!({"success":false,"error":ambiguity_message(reference, &ids)})
            }
            Err(_) => json!({"success":false,"error":"Internal server error"}),
        })
    }

    /// Invoke the similarity probe in an isolated record fixture.
    #[doc(hidden)]
    pub async fn similarity_probe_fixture(
        &self,
        project: &str,
        content: &str,
        rationale: Option<&str>,
    ) -> Option<Vec<serde_json::Value>> {
        let store = self.record_store()?;
        let embedding = write::policy::embedding_text(content, rationale);
        search::search_candidates(
            store,
            &search::Search {
                query: content,
                embed_text: Some(&embedding),
                project_id: Some(project),
                include_global: true,
                memory_type: None,
                limit: 5,
                min_score: 0.0,
                tags_all: &[],
                tags_any: &[],
                tags_none: &[],
            },
        )
        .await
        .ok()
    }

    fn state(&self) -> &Arc<OnceLock<MemoryStore>> {
        self.state.get_or_init(|| Arc::new(OnceLock::new()))
    }

    fn maintenance(&self) -> &graph::MaintenanceBinding {
        self.maintenance.get_or_init(Arc::default)
    }

    fn gate(&self) -> &Arc<OnceLock<Gate>> {
        self.gate.get_or_init(Arc::default)
    }

    /// Serve related memories and graph search through the admitted memory family.
    pub async fn dispatch_mem2_read(
        &self,
        tool: &str,
        context: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        let store = self.mcp_record_store()?;
        let has_verified_project = context
            .project_id
            .as_deref()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        // Graph search without a project reads global entities. Related-memory reads
        // without a project can span projects and still require a dispatch project.
        let global_graph_search = tool == "search_knowledge_graph"
            && context.project_id.is_none()
            && mcp::scope::ToolScope::of(context).is_ok_and(|scope| !scope.confined);
        if !has_verified_project && !global_graph_search {
            return Err(ToolError::Failed {
                code: "PROJECT_REQUIRED".into(),
                message: "Memory reads require a verified project".into(),
            });
        }
        mcp::mem2_tools::Mem2Tools::new(store.family_context().clone())
            .invoke(tool, context, arguments)
            .await
    }

    /// Dispatch an admitted maintenance tool through the serve generation's shared binding.
    pub async fn dispatch_mem2_maintenance(
        &self,
        tool: &str,
        context: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        let store = self.mcp_record_store()?;
        let family = store.family_context();
        let binding = self.maintenance();
        let service = binding
            .get()
            .or_else(|| {
                // An explicitly native tool can also be selected while HTTP is on Proxy.
                let service = graph::Maintenance::new(family)?;
                Some(binding.get_or_init(|| service))
            })
            .ok_or_else(|| ToolError::Failed {
                code: "memory_unavailable".into(),
                message: "Memory tools are unavailable".into(),
            })?;
        mcp::mem2_tools::Mem2Tools::new(family.clone())
            .with_maintenance(Arc::clone(service))
            .invoke(tool, context, arguments)
            .await
    }

    fn mcp_record_store(&self) -> Result<&MemoryStore, ToolError> {
        self.record_store().ok_or_else(|| ToolError::Failed {
            code: gobby_core::domain_error::DomainErrorClass::Unavailable
                .as_str()
                .into(),
            message: "Memory tools are not active".into(),
        })
    }

    fn record_store(&self) -> Option<&MemoryStore> {
        let admitted = match self.records {
            Records::Dormant => false,
            Records::Fixture => true,
            Records::Serve { .. } => self.gate().get().is_some_and(Gate::admits),
        };
        self.state().get().filter(|_| admitted)
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for MemoryFamily {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[http::PREFIX, dream_http::PREFIX]
    }

    fn claims(&self, parts: &Parts) -> bool {
        if let Records::Serve { http_native } = self.records {
            return http_native
                && (http::record_request(&parts.method, &parts.uri)
                    || http::restore_upload::claims(&parts.method, parts.uri.path())
                    || http::graph_read_request(&parts.method, parts.uri.path())
                    || graph::maintenance_claims(&parts.method, parts.uri.path())
                    || dream_http::claims(&parts.method, parts.uri.path()));
        }
        if dream_http::claims(&parts.method, parts.uri.path()) {
            return self.admits_dreams();
        }
        self.records == Records::Fixture
            && self.state().get().is_some()
            && self.gate().get().is_some_and(Gate::admits)
            // Any attached admission: the handlers answer each caller class as Python does.
            // With none, Python answers and checks credentials itself.
            && parts.extensions.get::<Admission>().is_some()
            && http::record_request(&parts.method, &parts.uri)
    }

    fn router(&self) -> Router<S> {
        let dream_gate = self.serves_native_http().then(|| Arc::clone(self.gate()));
        let router = dream_http::router(Arc::clone(self.dream_binding()), dream_gate);
        match self.records {
            Records::Dormant => router,
            Records::Fixture => router.merge(http::router(Arc::clone(self.state()), None)),
            Records::Serve { http_native } => {
                let router = router.merge(http::router(
                    Arc::clone(self.state()),
                    Some(Arc::clone(self.gate())),
                ));
                if http_native {
                    let ready = (Arc::clone(self.state()), Arc::clone(self.gate()));
                    router
                        .merge(graph::maintenance_router(
                            Arc::clone(self.maintenance()),
                            Some(ready.clone()),
                        ))
                        .merge(http::restore_upload::router(ready))
                } else {
                    router
                }
            }
        }
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }

    fn start<'a>(&'a self, context: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            let pool = context.serve_pool();
            if self.records != Records::Dormant && self.gate().get().is_none() {
                if self.serves_native_http()
                    && self.dream_binding().get().is_none()
                    && let Some(pool) = &pool
                {
                    let planner = dream::ServiceDreamPlanner::new(context.clone());
                    let config = dream::DreamServiceConfig::from_epoch(&context.config_epoch());
                    let service = dream::MemoryDreamService::new(Arc::clone(pool), planner, config)
                        .with_context(context.clone());
                    self.bind_dream_http(Arc::new(service));
                }
                let dream = (self.records == Records::Fixture
                    || (self.serves_native_http() && self.dream_binding().get().is_some()))
                .then(|| self.dream_binding());
                let gate = Gate::start(RouteFamily::<S>::name(self), context, dream)?;
                let _ = self.gate().set(gate);
            }
            if let Some(pool) = pool {
                self.state()
                    .get_or_init(|| MemoryStore::new(pool, context.clone()));
                if let Records::Serve { http_native: true } = self.records
                    && self.maintenance().get().is_none()
                {
                    let service =
                        graph::Maintenance::new(context).ok_or_else(|| HookError::Ordinary {
                            message: "Memory maintenance coordination is unavailable".to_owned(),
                        })?;
                    let _ = self.maintenance().set(service);
                }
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

    fn deactivate(&self, _mode: StopMode) -> BoxFut<'_, Result<(), StopFailure>> {
        Box::pin(async {
            if matches!(
                self.state().get().and_then(MemoryStore::lease_state),
                Some(LeaseState::Lost | LeaseState::Standby)
            ) && let Some(dream) = self.dream_binding().get()
            {
                dream.suspend().await;
            }
            Ok(())
        })
    }
}

impl BrowserScope for MemoryFamily {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if graph::status_claims(method, path) || dream_http::status_request(method, path) {
            return Some(ObjectScope::ProjectSelector);
        }
        let record_read = !matches!(
            http::record_row(method, path),
            None | Some(http::Row::Write)
        );
        let graph_read = http::graph_read_request(method, path);
        (record_read || graph_read).then_some(ObjectScope::ProjectSelector)
    }
}
