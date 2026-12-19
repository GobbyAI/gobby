use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pending_tool_context::{ContextScope, PendingToolContexts};
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_sessions::model::SessionRow;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::condition::helpers::paths::PathHost;
use gobby_workflows::engine::compiled::HubRuleSource;
use gobby_workflows::engine::driver::{
    DeliveryOwnership, DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
    StopAnalysisHost,
};
use gobby_workflows::engine::native_driver::{
    DriverStore, HubDriverStore, NativeRuleDriver, OwnedHubDriverStore,
};
use gobby_workflows::event::{HookDecision, HookEventType};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_execution::UnboundCheckoutBackend;
use crate::front_door::hook_runtime::observer_host::archive_dir;
use crate::hook_fact_reads::HookFactReads;

pub(super) struct LendingDriver {
    pub driver: NativeRuleDriver<HubRuleSource, OwnedHubDriverStore>,
    pub pool: Arc<Pool>,
    pub hub: Uuid,
    pub paths: Option<PathHost>,
    /// The transcript archive while the published epoch configures none.
    pub archive_dir: PathBuf,
    pub user_home: PathBuf,
    pub config: watch::Receiver<ConfigEpoch>,
    pub boot_at: OffsetDateTime,
    pub pending: Arc<PendingToolContexts>,
}

impl LendingDriver {
    async fn session(
        &self,
        scope: ContextScope,
        deadline: std::time::Instant,
    ) -> Option<SessionRow> {
        let rows = tokio::time::timeout_at(
            deadline.into(),
            self.pool.transaction(None, async |tx| {
                session_rows(
                    tx,
                    SessionSelector::SessionIds(&[scope.session]),
                    RowLock::None,
                )
                .await
            }),
        )
        .await
        .ok()?
        .ok()?;
        rows.into_iter().find(|row| {
            row.project_id == scope.project
                && row.machine_id == scope.machine
                && row.source == scope.source.as_str()
        })
    }

    fn stop_reads(
        &self,
        reads: HookFactReads<UnboundCheckoutBackend>,
    ) -> HookFactReads<UnboundCheckoutBackend> {
        let config = self
            .config
            .borrow()
            .active_values
            .get("validation_detection")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let Ok(settings) = serde_json::from_value::<ValidationDetectionConfig>(config) else {
            return reads;
        };
        let roots: Vec<PathBuf> = self
            .paths
            .iter()
            .flat_map(|host| host.transcript_roots.iter().map(PathBuf::from))
            .collect();
        let archive = archive_dir(&self.archive_dir, &self.config.borrow());
        reads.with_stop_evidence(
            settings,
            TranscriptRoots {
                transcript_roots: &roots,
                archive_dir: &archive,
            },
        )
    }
}

impl RuleDriver for LendingDriver {
    fn evaluate<'a>(
        &'a self,
        mut input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let event_kind = input.event.event_type;
            let direct = input.event.metadata.get("_mcp_proxy_direct_before_tool")
                == Some(&Value::Bool(true));
            let host_paths = (input.checkout_origin == EpochScope::Local
                && (!direct || input.event.cwd.is_some()))
            .then_some(self.paths.as_ref())
            .flatten();
            if !matches!(
                event_kind,
                HookEventType::BeforeTool
                    | HookEventType::AfterTool
                    | HookEventType::Stop
                    | HookEventType::SessionEnd
            ) {
                return match host_paths {
                    Some(paths) => {
                        self.driver
                            .evaluate_with_path_host(input, paths, None)
                            .await
                    }
                    None => self.driver.evaluate(input).await,
                };
            }
            let (Some(session), PassProject::Project(project)) = (input.session_id, input.project)
            else {
                return match host_paths {
                    Some(paths) => {
                        self.driver
                            .evaluate_with_path_host(input, paths, None)
                            .await
                    }
                    None => self.driver.evaluate(input).await,
                };
            };
            let scope = ContextScope {
                machine: match input.checkout_origin {
                    EpochScope::Local => self.hub,
                    EpochScope::Remote(machine) => machine,
                },
                project,
                session,
                source: input.event.source,
            };
            let Some(row) = self.session(scope, input.deadline).await else {
                return match host_paths {
                    Some(paths) => {
                        self.driver
                            .evaluate_with_path_host(input, paths, None)
                            .await
                    }
                    None => self.driver.evaluate(input).await,
                };
            };
            let pending = match (event_kind, direct) {
                (HookEventType::BeforeTool, false) => Some(input.event.data.clone()),
                (HookEventType::AfterTool, false) => {
                    self.pending.complete(scope, &input.event.data);
                    None
                }
                (HookEventType::SessionEnd, false) => {
                    self.pending.clear(scope);
                    None
                }
                _ => None,
            };
            let checkout = if matches!(event_kind, HookEventType::BeforeTool | HookEventType::Stop)
                && (!direct || input.event.cwd.is_some())
            {
                let cwd = input.event.cwd.as_deref();
                let store = HubDriverStore::new(&self.pool).with_machine_id(self.hub);
                tokio::time::timeout_at(
                    input.deadline.into(),
                    store.checkout_roots(input.checkout_origin, row.project_id, cwd),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|roots| roots.overlay.or(roots.primary))
            } else {
                None
            };
            let reads = HookFactReads::new(
                Arc::clone(&self.pool),
                input.checkout_origin,
                row.project_id,
                row.id,
                Some(self.hub),
                input.deadline,
                || UnboundCheckoutBackend,
            );
            let reads = if event_kind == HookEventType::Stop {
                self.stop_reads(reads)
            } else {
                reads
            };
            let stop = (event_kind == HookEventType::Stop).then(|| StopAnalysisHost {
                reads: &reads,
                project_path: checkout.as_deref(),
                execution_home: (input.checkout_origin == EpochScope::Local)
                    .then(|| self.user_home.to_str())
                    .flatten(),
                boot_at: self.boot_at,
            });
            // Reborrow the delivery ports for the lifetime of these delivery-local facts.
            let evaluation = DriverInput {
                event: &mut *input.event,
                admission: &mut *input.admission,
                session_queries: input.session_queries.as_deref_mut().map(|queries| {
                    queries
                        as &mut (
                                 dyn gobby_workflows::condition::helpers::sessions::HelperQueries
                                     + Send
                             )
                }),
                ownership: if event_kind == HookEventType::BeforeTool {
                    input.ownership.take().or_else(|| {
                        checkout.as_ref().map(|path| DeliveryOwnership {
                            reads: &reads,
                            project_path: path.clone(),
                        })
                    })
                } else {
                    input.ownership.take()
                },
                ..input
            };
            let outcome = match (host_paths, stop) {
                (Some(paths), stop) => {
                    self.driver
                        .evaluate_with_path_host(evaluation, paths, stop)
                        .await
                }
                (None, Some(stop)) => {
                    self.driver
                        .evaluate_with_stop_analysis(evaluation, stop)
                        .await
                }
                (None, None) => self.driver.evaluate(evaluation).await,
            }?;
            if let Some(pending) = pending
                && outcome.response.decision == HookDecision::Allow
                && outcome.response.modified_input.is_none()
            {
                let agent_id = ["agent_id", "subagent_id"]
                    .into_iter()
                    .filter_map(|field| pending.get(field).and_then(Value::as_str))
                    .map(str::trim)
                    .find(|id| !id.is_empty());
                self.pending.remember(scope, &pending, agent_id);
            }
            Ok(outcome)
        })
    }

    fn outcome_snapshot(&self) -> gobby_workflows::engine::driver::OutcomeSnapshot {
        self.driver.outcome_snapshot()
    }
}
