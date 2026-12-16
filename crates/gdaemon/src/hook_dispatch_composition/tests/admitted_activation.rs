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
    sessions::{activation::UnboundDeferredMaterialization, coordinator::SessionCoordinator},
};
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
use gobby_workflows::{
    engine::driver::{DriverError, PassProject},
    event::{HookDecision, HookEvent},
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    FOREIGN, FOREIGN_SESSION, Fixture, HUB, LOCAL_SESSION, PROJECT, Release, Seen, database, event,
    seed,
};
use super::{HubRuleSource, NativeRuleDriver, OwnedHubDriverStore, hook_definition_reads};
use crate::{
    front_door::hook_runtime::policy::SessionActivation,
    hook_dispatch_composition::HookDispatchComposition, lifecycle::worker_ops::WorkerOps,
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
                handlers: fixture.as_ref(),
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };
            let mut manager = HookManager::default();
            for (scope, session_id, refused) in [
                (EpochScope::Local, FOREIGN_SESSION, true),
                (EpochScope::Local, LOCAL_SESSION, false),
                (EpochScope::Remote(FOREIGN), FOREIGN_SESSION, false),
            ] {
                fixture.seen.lock().unwrap().clear();
                let mut hook = event(session_id);
                let response = composition
                    .dispatch_with_activation(
                        &mut manager,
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
            Ok(())
        })
}
