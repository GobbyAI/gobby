use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_ai::llm::{FeatureRoutingError, validate_feature_routing};
use gobby_core::{
    family::{ConfigEpoch, FamilyContext, LeaseState},
    postgres_pool::{FenceCapture, Pool, TransactionError},
    route_family::BoxFut,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, oneshot, watch},
    task::JoinSet,
};
use uuid::Uuid;

use super::{
    ActiveRun, Admission, DreamApplyError, DreamPlanner, DreamPlannerSettings, DreamRun,
    DreamScope, DreamStore, DreamStoreError, DreamStoredVectors, DreamSweep, DreamSweepConfig,
    DreamSweepError, DreamSweepMode, DreamSweepOptions, DreamSweepResult, RunEnding, aggregate,
    report,
};
use crate::graph::{GraphQueue, dream_vectors};

pub(crate) const UNAVAILABLE: &str = "memory dream coordinator is unavailable";
const ADMITTED_PLANNER: &str = "_admitted_planner";

pub(crate) type DreamBinding = Arc<OnceLock<Arc<dyn DreamService>>>;

pub(crate) trait DreamService: Send + Sync {
    fn suspend(&self) -> BoxFut<'_, ()>;
    fn recover(&self, store: DreamStore) -> BoxFut<'_, Result<(), DreamStoreError>>;
    fn trigger(
        self: Arc<Self>,
        request: DreamRunRequest,
    ) -> BoxFut<'static, Result<Admission, DreamServiceError>>;
    fn status(&self, id: Uuid) -> BoxFut<'_, Result<Option<DreamRun>, DreamStoreError>>;
    fn decisions(
        &self,
        id: Uuid,
        offset: i64,
        limit: i64,
    ) -> BoxFut<'_, Result<Value, DreamStoreError>>;
    fn revert(self: Arc<Self>, id: Uuid) -> BoxFut<'static, Result<Value, DreamApplyError>>;
    fn run_nightly(
        self: Arc<Self>,
        stop: watch::Receiver<bool>,
    ) -> BoxFut<'static, Result<String, super::NightlyDreamError>>;
}

impl<P: DreamPlanner + Send + 'static> DreamService for MemoryDreamService<P> {
    fn run_nightly(
        self: Arc<Self>,
        stop: watch::Receiver<bool>,
    ) -> BoxFut<'static, Result<String, super::NightlyDreamError>> {
        Box::pin(async move { self.run_nightly_owned(Some(stop)).await })
    }

    fn suspend(&self) -> BoxFut<'_, ()> {
        Box::pin(async { self.background.lock().await.suspend().await })
    }

    fn recover(&self, store: DreamStore) -> BoxFut<'_, Result<(), DreamStoreError>> {
        Box::pin(async move {
            let mut background = self.background.lock().await;
            background.suspend().await;
            let _execution = self.execution.lock().await;
            store.reconcile_orphaned_runs().await?;
            if matches!(background.state, BackgroundState::Suspended) {
                background.state = BackgroundState::Open;
            }
            Ok(())
        })
    }

    fn trigger(
        self: Arc<Self>,
        request: DreamRunRequest,
    ) -> BoxFut<'static, Result<Admission, DreamServiceError>> {
        Box::pin(async move {
            if request.project_id.is_some() {
                self.start(&request).await
            } else {
                self.start_all_due_projects(&request).await
            }
        })
    }

    fn status(&self, id: Uuid) -> BoxFut<'_, Result<Option<DreamRun>, DreamStoreError>> {
        Box::pin(MemoryDreamService::status(self, id))
    }

    fn decisions(
        &self,
        id: Uuid,
        offset: i64,
        limit: i64,
    ) -> BoxFut<'_, Result<Value, DreamStoreError>> {
        Box::pin(self.store.decision_page(id, offset, limit))
    }

    fn revert(self: Arc<Self>, id: Uuid) -> BoxFut<'static, Result<Value, DreamApplyError>> {
        Box::pin(async move { MemoryDreamService::revert(&self, id).await })
    }
}

pub(crate) fn trigger_payload(result: Result<Admission, DreamServiceError>) -> Value {
    match result {
        Ok(Admission::Admitted(run_id) | Admission::Resumed(run_id)) => {
            json!({"success": true, "run_id": run_id, "status": "running", "coalesced": false})
        }
        Ok(Admission::Coalesced(active)) => json!({
            "success": true, "run_id": active.run_id, "status": "running", "coalesced": true,
            "active": active_payload(active),
        }),
        Ok(Admission::Conflict(active)) => json!({
            "success": false, "error": "a memory dream run is already active with incompatible options",
            "error_code": "dream_run_conflict", "conflict": active_payload(active),
        }),
        Err(error @ DreamServiceError::InvalidPlannerRouting(_)) => {
            json!({"success": false, "error_code": "unavailable", "error": error.to_string()})
        }
        Err(
            error @ (DreamServiceError::Disabled
            | DreamServiceError::ConflictingScope
            | DreamServiceError::InvalidAggregateScope),
        ) => {
            json!({"success": false, "error": error.to_string()})
        }
        Err(_) => {
            json!({"success": false, "status": "failed", "error": "Failed to launch memory dream run"})
        }
    }
}

fn active_payload(active: ActiveRun) -> Value {
    json!({
        "run_id": active.run_id,
        "scope": active.scope,
        "options": public_run_options(active.options),
        "phase": active.phase,
        "checkpoint": active.checkpoint,
    })
}

fn public_run_options(mut options: Value) -> Value {
    if let Some(fields) = options.as_object_mut() {
        fields.remove(ADMITTED_PLANNER);
    }
    options
}

/// `use_z` writes UTC as `Z`, as Python's HTTP answer does; its MCP answer writes `+00:00`.
pub(crate) fn status_payload(run: DreamRun, use_z: bool) -> Value {
    let timestamp = |time| timestamp(time, use_z);
    let error = match (run.status.as_str(), run.error) {
        ("failed", Some(error)) if error == "invalid dream prompt" => {
            Some(format!("{error}: {}", DreamSweepConfig::DEFAULT_PROMPT_KEY))
        }
        (_, error) => error,
    };
    json!({"success": true, "run": {
        "id": run.id,
        "project_id": run.project_id,
        "status": run.status,
        "dry_run": run.dry_run,
        "options": public_run_options(run.options),
        "plan": run.plan,
        "summary": run.summary,
        "checkpoint": run.checkpoint,
        "error": error,
        "started_at": run.started_at.map(timestamp),
        "completed_at": run.completed_at.map(timestamp),
        "reverted_at": run.reverted_at.map(timestamp),
        "created_at": timestamp(run.created_at),
        "updated_at": timestamp(run.updated_at),
    }})
}

fn timestamp(time: SystemTime, use_z: bool) -> String {
    let time = DateTime::<Utc>::from(time);
    let precision = if time.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, use_z)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DreamRunRequest {
    pub project_id: Option<Uuid>,
    pub global_only: bool,
    pub include_global: Option<bool>,
    pub dry_run: bool,
    pub skip_consolidation: bool,
    pub memory_type: Option<String>,
    pub full_sweep: bool,
}

impl DreamRunRequest {
    pub(super) fn sweep_options(&self) -> DreamSweepOptions {
        let scope = match self.project_id {
            Some(id) if self.include_global == Some(true) => DreamScope::ProjectAndGlobal(id),
            Some(id) => DreamScope::Project(id),
            None if self.global_only => DreamScope::Global,
            None => DreamScope::All,
        };
        let mode = if self.skip_consolidation {
            DreamSweepMode::Inventory
        } else if self.dry_run {
            DreamSweepMode::DryRun
        } else {
            DreamSweepMode::Apply
        };
        DreamSweepOptions {
            scope,
            mode,
            memory_type: self.memory_type.clone(),
            skip_consolidation: self.skip_consolidation,
        }
    }
}

#[derive(Clone)]
pub struct DreamServiceConfig {
    pub enabled: bool,
    pub include_global_memories: bool,
    pub reconcile_after_revert: bool,
    pub sweep: DreamSweepConfig,
    pub report_roots: BTreeMap<Uuid, PathBuf>,
    pub current_project_id: Option<Uuid>,
    pub platform_truth_digest_hash: Option<String>,
}

impl Default for DreamServiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_global_memories: true,
            reconcile_after_revert: true,
            sweep: DreamSweepConfig::default(),
            report_roots: BTreeMap::new(),
            current_project_id: None,
            platform_truth_digest_hash: None,
        }
    }
}

impl DreamServiceConfig {
    /// Build the scheduler action from the same settings the nightly sweep uses.
    pub fn nightly_action_config(&self) -> Result<Value, super::NightlyDreamError> {
        super::nightly::action_config(&self.sweep)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DreamServiceError {
    #[error(transparent)]
    Store(#[from] DreamStoreError),
    #[error("memory.dream.{0}")]
    InvalidPlannerRouting(FeatureRoutingError),
    #[error("memory dream is disabled")]
    Disabled,
    #[error("global_only and project_id are mutually exclusive")]
    ConflictingScope,
    #[error("an all-due dream cannot specify a project or global-only scope")]
    InvalidAggregateScope,
    #[error("another memory dream run is active: {0}")]
    Conflict(Uuid),
    #[error("memory dream service is shutting down")]
    ShuttingDown,
}

#[derive(Default)]
struct Background {
    state: BackgroundState,
    jobs: JoinSet<()>,
}

#[derive(Default)]
enum BackgroundState {
    #[default]
    Open,
    Suspended,
    // A cancelled or failed shutdown can retry reconciliation under its original fence.
    Stopping(FenceCapture),
    Stopped,
}

impl Background {
    async fn suspend(&mut self) {
        self.state = match self.state {
            BackgroundState::Open | BackgroundState::Suspended => BackgroundState::Suspended,
            BackgroundState::Stopping(_) | BackgroundState::Stopped => BackgroundState::Stopped,
        };
        self.jobs.shutdown().await;
    }
}

pub struct MemoryDreamService<P> {
    store: DreamStore,
    planner: P,
    config: DreamServiceConfig,
    context: Option<FamilyContext>,
    execution: Mutex<()>,
    background: Mutex<Background>,
}

impl<P: DreamPlanner> MemoryDreamService<P> {
    /// The settings in force now: a bound context's live values, with this service's own scope.
    fn settings(&self) -> DreamServiceConfig {
        let epoch = self.context.as_ref().map(FamilyContext::config_epoch);
        self.settings_from(epoch.as_ref())
    }

    fn settings_from(&self, epoch: Option<&ConfigEpoch>) -> DreamServiceConfig {
        let config = self.config.clone();
        let Some(epoch) = epoch else {
            return config;
        };
        let mut live = DreamServiceConfig::from_epoch(epoch);
        live.report_roots = config.report_roots;
        live.current_project_id = config.current_project_id;
        live.platform_truth_digest_hash = config.platform_truth_digest_hash;
        live.sweep.truth_digest = config.sweep.truth_digest;
        live
    }

    /// The vector store one run searches. A run that needs one fails without it.
    fn vectors(&self, config: &DreamSweepConfig) -> Option<DreamStoredVectors> {
        let context = self.context.as_ref()?;
        if !config.related_evidence_enabled {
            return None;
        }
        // Store errors can name the database endpoint, so the log keeps only the class.
        dream_vectors(context, config.evidence_channel_timeout).unwrap_or_else(|_| {
            tracing::warn!(target: "gobby.memory", "Memory dream vector store unavailable");
            None
        })
    }

    /// Return the restart-protected action settings for the configured sweep.
    pub fn nightly_action_config(&self) -> Result<Value, super::NightlyDreamError> {
        self.settings().nightly_action_config()
    }

    async fn nightly(
        &self,
        stop: Option<watch::Receiver<bool>>,
    ) -> Result<String, super::NightlyDreamError> {
        if stop.as_ref().is_some_and(|stop| *stop.borrow()) {
            return Err(super::NightlyDreamError::Stopped);
        }
        let epoch = self.context.as_ref().map(FamilyContext::config_epoch);
        if epoch.as_ref().is_some_and(|epoch| {
            epoch.revision <= 0
                || [
                    "memory.dream.min_action_confidence",
                    "memory.dream.min_delete_confidence",
                    "memory.dream.min_rescope_confidence",
                ]
                .iter()
                .any(|key| {
                    epoch.active_values.get(*key).is_some_and(|value| {
                        !value
                            .as_f64()
                            .is_some_and(|ratio| (0.0..=1.0).contains(&ratio))
                    })
                })
                || epoch
                    .active_values
                    .get("memory.dream.enabled")
                    .is_some_and(|value| !value.is_boolean())
        }) {
            return Ok("memory dream skipped: configuration unavailable or invalid".to_owned());
        }
        let config = self.settings_from(epoch.as_ref());
        config
            .sweep
            .max_runtime
            .ok_or(super::NightlyDreamError::Unbounded)?;
        let id = match self
            .admit_with_settings(&DreamRunRequest::default(), true, &config)
            .await?
        {
            Admission::Admitted(id) | Admission::Resumed(id) => id,
            Admission::Coalesced(active) => {
                return Ok(format!(
                    "memory dream coalesced onto active run {}",
                    active.run_id
                ));
            }
            Admission::Conflict(active) => {
                return Ok(format!(
                    "memory dream skipped: active run {}",
                    active.run_id
                ));
            }
        };
        // The aggregate sweep's future is large. Keep it out of the cancellation select's frame.
        let execute = Box::pin(self.execute_with_settings(id, Some(config)));
        let completed = if let Some(mut stop) = stop {
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopping| *stopping) => None,
                run = execute => Some(run),
            }
        } else {
            Some(execute.await)
        };
        match completed {
            Some(run) => super::nightly::outcome(&run?),
            None => {
                self.store.interrupt_cancelled_run(id).await?;
                Err(super::NightlyDreamError::Stopped)
            }
        }
    }

    pub fn new(pool: Arc<Pool>, planner: P, mut config: DreamServiceConfig) -> Self {
        config.sweep.dry_run_max_candidates.get_or_insert(1000);
        Self {
            store: DreamStore::new(pool),
            planner,
            config,
            context: None,
            execution: Mutex::new(()),
            background: Mutex::new(Background::default()),
        }
    }

    /// Binds runs and reverts to the family's live settings, vector store and reconciliation.
    pub fn with_context(mut self, context: FamilyContext) -> Self {
        self.context = Some(context);
        self
    }

    pub async fn admit(&self, request: &DreamRunRequest) -> Result<Admission, DreamServiceError> {
        self.admit_request(request, false).await
    }

    pub async fn admit_all_due_projects(
        &self,
        request: &DreamRunRequest,
    ) -> Result<Admission, DreamServiceError> {
        self.admit_request(request, true).await
    }

    async fn admit_request(
        &self,
        request: &DreamRunRequest,
        all_due: bool,
    ) -> Result<Admission, DreamServiceError> {
        self.admit_with_settings(request, all_due, &self.settings())
            .await
    }

    async fn admit_with_settings(
        &self,
        request: &DreamRunRequest,
        all_due: bool,
        config: &DreamServiceConfig,
    ) -> Result<Admission, DreamServiceError> {
        if !config.enabled {
            return Err(DreamServiceError::Disabled);
        }
        if request.global_only && request.project_id.is_some() {
            return Err(DreamServiceError::ConflictingScope);
        }
        if all_due && (request.project_id.is_some() || request.global_only) {
            return Err(DreamServiceError::InvalidAggregateScope);
        }
        let planner = &config.sweep.planner;
        if let Err(error) = validate_feature_routing(&planner.profile, &planner.candidates) {
            let error = DreamServiceError::InvalidPlannerRouting(error);
            tracing::warn!(target: "gobby.memory", "Memory dream planner routing is invalid");
            return Err(error);
        }
        let mut options = json!(request);
        options[ADMITTED_PLANNER] = json!(planner);
        if request.project_id.is_some() {
            options["include_global"] = json!(
                request
                    .include_global
                    .unwrap_or(config.include_global_memories)
            );
        }
        if all_due || (request.project_id.is_none() && !request.global_only) {
            options["aggregate"] = json!(true);
        }
        Ok(self
            .store
            .admit(request.project_id, request.dry_run, &options)
            .await?)
    }

    pub async fn status(&self, id: Uuid) -> Result<Option<DreamRun>, DreamStoreError> {
        self.store.get(id).await
    }

    pub async fn reconcile_interrupted_dream_runs(&self) -> Result<Vec<Uuid>, DreamStoreError> {
        let _execution = self.execution.lock().await;
        self.store.reconcile_interrupted_runs().await
    }

    async fn revert_and_reconcile(&self, id: Uuid) -> Result<Value, DreamApplyError> {
        let _execution = self.execution.lock().await;
        let mut result = self.store.revert_run(id, SystemTime::now()).await?;
        let restored = ["restored", "deleted_created_memories"]
            .iter()
            .any(|count| result[*count].as_u64().is_some_and(|count| count > 0));
        // The revert has committed, so a failed reconcile is reported beside its result.
        if let Some(context) = &self.context
            && result["success"] == true
            && restored
            && self.settings().reconcile_after_revert
        {
            match GraphQueue::reconcile_applied(context).await {
                Ok(report) => result["reconcile"] = report,
                Err(_) => {
                    tracing::warn!(target: "gobby.memory", "Memory dream revert reconcile failed");
                    result["reconcile_error"] = json!("Memory reconciliation failed");
                }
            }
        }
        Ok(result)
    }

    async fn execute_admission(&self, admission: Admission) -> Result<DreamRun, DreamServiceError> {
        match admission {
            Admission::Admitted(id) | Admission::Resumed(id) => {
                Ok(self.execute_with_settings(id, None).await?)
            }
            Admission::Coalesced(active) => Ok(self
                .status(active.run_id)
                .await?
                .ok_or(DreamStoreError::UnknownRun(active.run_id))?),
            Admission::Conflict(active) => Err(DreamServiceError::Conflict(active.run_id)),
        }
    }

    async fn execute_with_settings(
        &self,
        id: Uuid,
        config: Option<DreamServiceConfig>,
    ) -> Result<DreamRun, DreamStoreError> {
        let _execution = self.execution.lock().await;
        let run = self
            .status(id)
            .await?
            .ok_or(DreamStoreError::UnknownRun(id))?;
        if run.status != "running" {
            return Ok(run);
        }
        let mut request: DreamRunRequest = serde_json::from_value(run.options.clone())?;
        request.project_id = run.project_id;
        request.dry_run = run.dry_run;
        let service = config.unwrap_or_else(|| self.settings());
        let mut config = service.sweep.clone();
        // Older runs have no saved planner settings and use the current settings.
        if let Some(planner) = run.options.get(ADMITTED_PLANNER) {
            config.planner = match serde_json::from_value::<DreamPlannerSettings>(planner.clone()) {
                Ok(settings)
                    if validate_feature_routing(&settings.profile, &settings.candidates)
                        .is_ok() =>
                {
                    settings
                }
                _ => {
                    return fail_scope(
                        &self.store,
                        id,
                        &DreamSweepError::Store(DreamStoreError::InvalidPlannerSettings),
                    )
                    .await;
                }
            };
        }
        let vectors = self.vectors(&config);
        let mut sweep = DreamSweep::new(&self.store, &self.planner);
        if let Some(context) = &self.context {
            sweep = sweep.with_reconcile_context(context);
        }
        if let Some(vectors) = &vectors {
            sweep = sweep.with_vectors(vectors);
        }
        if request.full_sweep {
            config.redream_after = Duration::ZERO;
        }
        if run.options["aggregate"] == true {
            return match aggregate::execute(&self.store, &sweep, &run, &request, &config, &service)
                .await
            {
                Ok(run) => Ok(run),
                Err(error) => fail_scope(&self.store, id, &DreamSweepError::Store(error)).await,
            };
        }
        if !request.global_only
            && (request.project_id.is_none() || request.project_id != service.current_project_id)
        {
            config.truth_digest = None;
        }
        let options = request.sweep_options();
        let result = async {
            let narrative = report::previous_narrative(&self.store, &run).await;
            let mut state = sweep
                .begin_for_service(&run, &options, &config, narrative)
                .await?;
            while sweep.run_unit(&mut state).await? {}
            sweep.finalize_for_service(state).await
        }
        .await;
        let mut finished = match result {
            Ok(result) => complete_scope(&self.store, id, result, false).await,
            Err(error) => fail_scope(&self.store, id, &error).await,
        }?;
        report::publish(&self.store, &mut finished, &service.report_roots).await;
        Ok(finished)
    }

    pub async fn render_report(&self, id: Uuid) -> Result<String, DreamStoreError> {
        let run = self
            .status(id)
            .await?
            .ok_or(DreamStoreError::UnknownRun(id))?;
        report::render(&self.store, &run).await
    }
}

impl<P: DreamPlanner + Send + 'static> MemoryDreamService<P> {
    pub async fn start(
        self: &Arc<Self>,
        request: &DreamRunRequest,
    ) -> Result<Admission, DreamServiceError> {
        self.launch(request, false).await
    }

    pub async fn start_all_due_projects(
        self: &Arc<Self>,
        request: &DreamRunRequest,
    ) -> Result<Admission, DreamServiceError> {
        self.launch(request, true).await
    }

    async fn launch(
        self: &Arc<Self>,
        request: &DreamRunRequest,
        aggregate: bool,
    ) -> Result<Admission, DreamServiceError> {
        // A queued launch and its spawned job both belong to the same lease.
        let capture = self.capture()?;
        let mut background = self.background.lock().await;
        if !matches!(background.state, BackgroundState::Open) {
            return Err(DreamServiceError::ShuttingDown);
        }
        while background.jobs.try_join_next().is_some() {}
        let admission = capture
            .clone()
            .scope(self.admit_request(request, aggregate))
            .await?;
        if let Admission::Admitted(id) | Admission::Resumed(id) = admission {
            let service = Arc::clone(self);
            background.jobs.spawn(capture.scope(async move {
                if let Err(error) = service.execute_with_settings(id, None).await {
                    let error = DreamSweepError::Store(error);
                    if fail_scope(&service.store, id, &error).await.is_err() {
                        tracing::warn!(target: "gobby.memory", "Could not persist memory dream run failure for {id}");
                    }
                }
            }));
        }
        Ok(admission)
    }

    /// Runs `work` as a job of this service, so a suspend, a stop or a caller that goes away ends it.
    /// `None` says that the service is closed or closed before the work was done. The job keeps the
    /// caller's fence. Without one it uses the pool's own, so a local revoke still refuses it.
    async fn own<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        let answer = {
            let mut background = self.background.lock().await;
            if !matches!(background.state, BackgroundState::Open) {
                return None;
            }
            while background.jobs.try_join_next().is_some() {}
            let (mut reply, answer) = oneshot::channel();
            background.jobs.spawn(FenceCapture::carry(async move {
                tokio::select! {
                    output = work => drop(reply.send(output)),
                    () = reply.closed() => {}
                }
            }));
            answer
        };
        answer.await.ok()
    }

    pub async fn run(
        self: &Arc<Self>,
        request: &DreamRunRequest,
    ) -> Result<DreamRun, DreamServiceError> {
        self.run_admitted(request.clone(), false).await
    }

    pub async fn run_all_due_projects(
        self: &Arc<Self>,
        request: &DreamRunRequest,
    ) -> Result<DreamRun, DreamServiceError> {
        self.run_admitted(request.clone(), true).await
    }

    async fn run_admitted(
        self: &Arc<Self>,
        request: DreamRunRequest,
        all_due: bool,
    ) -> Result<DreamRun, DreamServiceError> {
        let service = Arc::clone(self);
        self.own(async move {
            let admission = service.admit_request(&request, all_due).await?;
            service.execute_admission(admission).await
        })
        .await
        .ok_or(DreamServiceError::ShuttingDown)?
    }

    pub async fn execute_run(self: &Arc<Self>, id: Uuid) -> Result<DreamRun, DreamServiceError> {
        let service = Arc::clone(self);
        let run = self
            .own(async move { service.execute_with_settings(id, None).await })
            .await
            .ok_or(DreamServiceError::ShuttingDown)?;
        Ok(run?)
    }

    /// Run the nightly aggregate, or report the run that already owns admission.
    pub async fn run_nightly(self: &Arc<Self>) -> Result<String, super::NightlyDreamError> {
        self.run_nightly_owned(None).await
    }

    async fn run_nightly_owned(
        self: &Arc<Self>,
        stop: Option<watch::Receiver<bool>>,
    ) -> Result<String, super::NightlyDreamError> {
        let service = Arc::clone(self);
        self.own(async move { service.nightly(stop).await })
            .await
            .ok_or(DreamServiceError::ShuttingDown)?
    }

    /// Revert a run. A stop ends it between two memories, and a later revert finishes the rest.
    pub async fn revert(self: &Arc<Self>, id: Uuid) -> Result<Value, DreamApplyError> {
        let service = Arc::clone(self);
        self.own(async move { service.revert_and_reconcile(id).await })
            .await
            .ok_or(DreamApplyError::ShuttingDown)?
    }

    pub async fn shutdown(&self) -> Result<Vec<Uuid>, DreamStoreError> {
        let capture = self.capture();
        let owned = self.can_reconcile();
        let mut background = self.background.lock().await;
        let mut prepare = Ok(());
        if owned && self.can_reconcile() {
            match background.state {
                BackgroundState::Open => match capture {
                    Ok(capture) => background.state = BackgroundState::Stopping(capture),
                    Err(error) => {
                        background.state = BackgroundState::Stopped;
                        prepare = Err(error);
                    }
                },
                BackgroundState::Stopping(_) => prepare = capture.map(|_| ()),
                BackgroundState::Stopped => {}
                BackgroundState::Suspended => background.state = BackgroundState::Stopped,
            }
        } else {
            background.state = BackgroundState::Stopped;
        }
        background.jobs.shutdown().await;
        prepare?;
        if !self.can_reconcile() {
            background.state = BackgroundState::Stopped;
        }
        let BackgroundState::Stopping(capture) = &background.state else {
            return Ok(Vec::new());
        };
        let interrupted = capture
            .clone()
            .scope(self.reconcile_interrupted_dream_runs())
            .await?;
        background.state = BackgroundState::Stopped;
        Ok(interrupted)
    }

    fn can_reconcile(&self) -> bool {
        matches!(
            self.context.as_ref().and_then(FamilyContext::lease_state),
            None | Some(LeaseState::Active)
        )
    }

    fn capture(&self) -> Result<FenceCapture, DreamStoreError> {
        if let Some(capture) = FenceCapture::current_for(&self.store.pool) {
            Ok(capture)
        } else if FenceCapture::current().is_some() {
            Err(TransactionError::Unfenced.into())
        } else {
            Ok(self.store.pool.capture_fence())
        }
    }
}

pub(super) async fn complete_scope(
    store: &DreamStore,
    id: Uuid,
    mut result: DreamSweepResult,
    partial: bool,
) -> Result<DreamRun, DreamStoreError> {
    let run = store
        .get(id)
        .await?
        .ok_or(DreamStoreError::UnknownRun(id))?;
    let ending = if partial
        || run
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint["stop_reason"] == "window_exhausted")
    {
        RunEnding::Partial
    } else {
        RunEnding::Completed
    };
    if result.summary["narrative"]
        .as_str()
        .is_none_or(str::is_empty)
        && let Some(narrative) = report::previous_narrative(store, &run).await
    {
        result.summary["narrative"] = json!(narrative);
    }
    store
        .finish_run_with_plan(id, ending, &result.summary, Some(&result.plan), None)
        .await?
        .ok_or(DreamStoreError::UnknownRun(id))
}

pub(super) async fn fail_scope(
    store: &DreamStore,
    id: Uuid,
    error: &DreamSweepError,
) -> Result<DreamRun, DreamStoreError> {
    let run = store
        .get(id)
        .await?
        .ok_or(DreamStoreError::UnknownRun(id))?;
    if !matches!(run.status.as_str(), "running" | "started") {
        return Ok(run);
    }
    let reason = match error {
        DreamSweepError::Prompt(_) => "invalid dream prompt",
        DreamSweepError::Planner(_) => "dream planner failed",
        DreamSweepError::Evidence(_) => "dream evidence lookup failed",
        DreamSweepError::WorkUnitTimeout => "dream work unit timed out",
        DreamSweepError::InactiveRun => "dream sweep does not match the active run",
        DreamSweepError::Store(_) => "dream storage request failed",
    };
    store
        .finish_run(id, RunEnding::Failed, &json!({}), Some(reason))
        .await?
        .ok_or(DreamStoreError::UnknownRun(id))
}
