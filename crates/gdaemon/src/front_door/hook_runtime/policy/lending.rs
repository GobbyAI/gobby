use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pending_tool_context::{ContextScope, PendingToolContexts};
use gobby_runtime::classifier::default_validation_detection_config;
use gobby_sessions::model::SessionRow;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::condition::helpers::paths::PathHost;
use gobby_workflows::engine::compiled::HubRuleSource;
use gobby_workflows::engine::driver::{
    BlockingBudget, DeliveryOwnership, DriverError, DriverInput, DriverOutcome, PassProject,
    RuleDriver, StopAnalysisHost,
};
use gobby_workflows::engine::lifecycle::git_activity_detected;
use gobby_workflows::engine::native_driver::{
    DriverStore, HubDriverStore, NativeRuleDriver, OwnedHubDriverStore,
};
use gobby_workflows::engine::pass::PassDriver;
use gobby_workflows::event::{HookDecision, HookEventType};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_execution::node_checkout::NodeCheckout;
use crate::front_door::hook_runtime::observer_host::archive_dir;
use crate::hook_fact_reads::{HookFactReads, StopConfirmationModel, StopConfirmationSettings};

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
    /// Without it a Stop asks no model.
    pub stop_confirmation: Option<Arc<StopConfirmationModel>>,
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

    fn stop_reads(&self, reads: HookFactReads<NodeCheckout>) -> HookFactReads<NodeCheckout> {
        let config = self.config.borrow().clone();
        let detection = Value::Object(config.section("validation_detection"));
        let settings = serde_json::from_value(detection).unwrap_or_else(|_| {
            tracing::warn!(
                "Published validation_detection settings are invalid; Stop uses the defaults"
            );
            default_validation_detection_config()
        });
        let roots: Vec<PathBuf> = self
            .paths
            .iter()
            .flat_map(|host| host.transcript_roots.iter().map(PathBuf::from))
            .collect();
        let archive = archive_dir(&self.archive_dir, &config);
        let reads = reads.with_stop_evidence(
            settings,
            TranscriptRoots {
                transcript_roots: &roots,
                archive_dir: &archive,
            },
        );
        let Some(model) = &self.stop_confirmation else {
            return reads;
        };
        match StopConfirmationSettings::published(&config) {
            Some(settings) => reads.with_stop_confirmation(Arc::clone(&model.0), settings),
            None => reads,
        }
    }
}

impl RuleDriver for LendingDriver {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_within(input, None)
    }

    fn evaluate_within<'a>(
        &'a self,
        mut input: DriverInput<'a>,
        budget: Option<&'a BlockingBudget>,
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
                    | HookEventType::AfterAgent
                    | HookEventType::Stop
                    | HookEventType::SessionEnd
            ) {
                return self
                    .driver
                    .evaluate_delivery(input, host_paths, None, budget)
                    .await;
            }
            let (Some(session), PassProject::Project(project)) = (input.session_id, input.project)
            else {
                return self
                    .driver
                    .evaluate_delivery(input, host_paths, None, budget)
                    .await;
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
            // Before the row is read: a turn that ended leaves nothing pending, also when its
            // row cannot be read or the pass is refused.
            if matches!(
                event_kind,
                HookEventType::SessionEnd | HookEventType::AfterAgent | HookEventType::Stop
            ) && !input.event.agy_turn_continues()
            {
                self.pending.clear(scope);
            }
            let Some(row) = self.session(scope, input.deadline).await else {
                return self
                    .driver
                    .evaluate_delivery(input, host_paths, None, budget)
                    .await;
            };
            let flagged = |flag| input.event.metadata.get(flag) == Some(&Value::Bool(true));
            let pending = match event_kind {
                HookEventType::BeforeTool
                    if !direct && !flagged("_mcp_proxy_duplicate_before_tool") =>
                {
                    Some(input.event.data.clone())
                }
                // The gateway's own after pass leaves the call to the provider's after-tool.
                HookEventType::AfterTool if !flagged("_mcp_proxy_direct_after_tool") => {
                    self.pending.complete(scope, input.event);
                    // The gateway already completed the step for this call: the provider's
                    // own after-tool is its duplicate (result_handling.py's consume).
                    if self
                        .pending
                        .consume_direct_completion(scope, &input.event.data)
                    {
                        input
                            .event
                            .metadata
                            .insert("_mcp_proxy_duplicate_after_tool".to_owned(), json!(true));
                    }
                    None
                }
                _ => None,
            };
            let needs_ownership = event_kind == HookEventType::BeforeTool
                || (event_kind == HookEventType::AfterTool
                    && matches!(git_activity_detected(input.event), Ok(true)));
            let checkout = if (needs_ownership || event_kind == HookEventType::Stop)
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
            let node_checkout = NodeCheckout::current();
            node_checkout.require_project(row.project_id);
            let reads = HookFactReads::new(
                Arc::clone(&self.pool),
                input.checkout_origin,
                row.project_id,
                row.id,
                Some(self.hub),
                input.deadline,
                move || node_checkout.clone(),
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
                task_queries: input.task_queries.as_deref_mut().map(|queries| {
                    queries
                        as &mut (dyn gobby_workflows::condition::rule_queries::TaskQueries + Send)
                }),
                ownership: if needs_ownership {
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
            let outcome = self
                .driver
                .evaluate_delivery(evaluation, host_paths, stop, budget)
                .await?;
            if let Some(pending) = pending
                && outcome.response.decision == HookDecision::Allow
            {
                // A mark makes the gateway skip the step's before handlers, so only a call the
                // hook allowed with these very arguments may set one. Python marks every call.
                if outcome.response.modified_input.is_none() {
                    let agent_id = ["agent_id", "subagent_id"]
                        .into_iter()
                        .filter_map(|field| pending.get(field).and_then(Value::as_str))
                        .map(str::trim)
                        .find(|id| !id.is_empty());
                    self.pending.remember(scope, &pending, agent_id);
                } else {
                    self.pending.remember_rewritten(scope, &pending);
                }
            }
            Ok(outcome)
        })
    }

    fn outcome_snapshot(&self) -> gobby_workflows::engine::driver::OutcomeSnapshot {
        self.driver.outcome_snapshot()
    }

    fn installed_pass(&self) -> Option<Arc<PassDriver>> {
        self.driver.installed_pass()
    }
}
