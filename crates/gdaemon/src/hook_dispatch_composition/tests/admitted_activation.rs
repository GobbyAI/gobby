use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
};
use gobby_ingress::{
    pipeline::{
        DispatchError,
        compaction::UnboundCompactionReader,
        ordering::{AdmittedDelivery, HookCallerScope, HookManager},
    },
    seams::{HandlerError, HookHandlers},
    sessions::{activation::UnboundDeferredMaterialization, coordinator::SessionCoordinator},
};
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
use gobby_workflows::{
    engine::driver::{DriverError, PassProject},
    event::{HookDecision, HookEvent, HookEventType, HookResponse},
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    FOREIGN, FOREIGN_SESSION, Fixture, HUB, LOCAL_SESSION, PROJECT, Release, Seen, database, event,
    seed,
};
use super::{HubRuleSource, NativeRuleDriver, OwnedHubDriverStore, hook_definition_reads};
use crate::{
    agent_workspaces::AgentWorkspaceBinding, front_door::hook_runtime::policy::SessionActivation,
    hook_dispatch_composition::HookDispatchComposition,
    hook_preparation::SessionStartDefinitionActivation, lifecycle::worker_ops::WorkerOps,
};

#[derive(Debug, PartialEq)]
struct ActivationCall {
    session_id: Uuid,
    project: Option<Uuid>,
    scope: Option<EpochScope>,
    prior_rule_or_handler_calls: usize,
}

#[derive(Default)]
struct ActivationRecorder {
    calls: Mutex<Vec<ActivationCall>>,
    dispatch: Arc<Fixture>,
}

impl SessionActivation for ActivationRecorder {
    fn reconcile<'a>(
        &'a self,
        _event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        scope: Option<EpochScope>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(ActivationCall {
                session_id,
                project,
                scope,
                prior_rule_or_handler_calls: self.dispatch.seen.lock().unwrap().len(),
            });
            Err(DriverError::SeamUnavailable)
        })
    }
}

struct SessionStartHandlers<'a>(&'a Fixture);

impl HookHandlers for SessionStartHandlers<'_> {
    fn has_handler(&self, event: HookEventType) -> bool {
        event == HookEventType::SessionStart || self.0.has_handler(event)
    }

    fn handle_session_start<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async { Ok(HookResponse::default()) })
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.0.handle_session_end(event)
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.0.handle_event(event)
    }
}

#[test]
fn dormant_dispatch_reconciles_admitted_activation_before_rules() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-admitted-activation-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let activation = ActivationRecorder::default();
            let fixture = &activation.dispatch;
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker: WorkerOps = WorkerOps::new(worker_rx);
            let handlers = SessionStartHandlers(fixture.as_ref());
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
                receipt_inbox: None,
                terminal: fixture.as_ref(),
                refs: None,
                project_reads: fixture.as_ref(),
                health: fixture.as_ref(),
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: &handlers,
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };
            let manager = HookManager::default();
            for (scope, session_id, refused) in [
                (EpochScope::Local, FOREIGN_SESSION, true),
                (EpochScope::Local, LOCAL_SESSION, false),
                (EpochScope::Remote(FOREIGN), FOREIGN_SESSION, false),
            ] {
                fixture.seen.lock().unwrap().clear();
                let mut hook = event(session_id);
                let response = composition
                    .dispatch_with_activation(
                        &manager,
                        AdmittedDelivery {
                            event: &mut hook,
                            receipt_delivery_id: None,
                            scope,
                            caller: Some(HookCallerScope::Project {
                                caller_project: PROJECT,
                                admitted_project: Some(PROJECT),
                            }),
                            received_at: OffsetDateTime::UNIX_EPOCH,
                            deadline: Instant::now() + Duration::from_secs(5),
                            admission: &mut Release,
                        },
                        &activation,
                    )
                    .await;
                if refused {
                    assert!(matches!(response, Err(DispatchError::CallerScopeRefused)));
                    assert!(activation.calls.lock().unwrap().is_empty());
                    assert!(fixture.seen.lock().unwrap().is_empty());
                } else {
                    assert_eq!(response?.decision, HookDecision::Allow);
                    assert_eq!(
                        *fixture.seen.lock().unwrap(),
                        [
                            Seen::Rule(Some(session_id), PassProject::Project(PROJECT)),
                            Seen::Handler(serde_json::json!(session_id)),
                        ]
                    );
                }
            }
            assert_eq!(
                *activation.calls.lock().unwrap(),
                [
                    ActivationCall {
                        session_id: LOCAL_SESSION,
                        project: Some(PROJECT),
                        scope: Some(EpochScope::Local),
                        prior_rule_or_handler_calls: 0,
                    },
                    ActivationCall {
                        session_id: FOREIGN_SESSION,
                        project: Some(PROJECT),
                        scope: Some(EpochScope::Remote(FOREIGN)),
                        prior_rule_or_handler_calls: 0,
                    },
                ],
                "activation must run once for each verified scope before rules"
            );

            let definition = Uuid::new_v4();
            let name = "fixture-admitted-session-start";
            let body = json!({
                "provider": "inherit",
                "surfaces": ["persona"],
                "prompts": {"persona": "Fixture SessionStart persona."},
                "workflows": {"rule_selectors": {}},
            });
            pool.transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
                     VALUES ($1, $2, true, $3, 'custom')",
                    &[&definition, &name, &body],
                )
                .await?;
                tx.execute(
                    "INSERT INTO config_store (key, value) VALUES ('default_agent', $1)",
                    &[&json!(name).to_string()],
                )
                .await?;
                Ok::<_, gobby_core::postgres_pool::TransactionError>(())
            })
            .await?;
            let workspace = tempfile::tempdir()?;
            let binding = SessionStartDefinitionActivation::new(
                Arc::clone(&pool),
                AgentWorkspaceBinding::new(workspace.path().to_owned()),
                HUB,
            );
            let mut hook = event(LOCAL_SESSION);
            hook.event_type = HookEventType::SessionStart;
            fixture.seen.lock().unwrap().clear();
            let response = composition
                .dispatch_with_activation(
                    &manager,
                    AdmittedDelivery {
                        event: &mut hook,
                        receipt_delivery_id: None,
                        scope: EpochScope::Local,
                        caller: Some(HookCallerScope::Project {
                            caller_project: PROJECT,
                            admitted_project: Some(PROJECT),
                        }),
                        received_at: OffsetDateTime::UNIX_EPOCH,
                        deadline: Instant::now() + Duration::from_secs(5),
                        admission: &mut Release,
                    },
                    &binding,
                )
                .await?;
            assert_eq!(response.decision, HookDecision::Allow);
            assert!(
                fixture.seen.lock().unwrap().contains(&Seen::Rule(
                    Some(LOCAL_SESSION),
                    PassProject::Project(PROJECT)
                )),
                "SessionStart reaches rule evaluation with the admitted session"
            );
            let persisted = pool
                .get()
                .await?
                .query_opt(
                    "SELECT definition_id, session_project_id
                     FROM session_agent_definition_bindings WHERE session_id = $1",
                    &[&LOCAL_SESSION],
                )
                .await?
                .map(|row| (row.get::<_, Uuid>(0), row.get::<_, Option<Uuid>>(1)));
            assert_eq!(
                persisted,
                Some((definition, Some(PROJECT))),
                "admitted local SessionStart persists the configured definition binding"
            );
            Ok(())
        })
}
