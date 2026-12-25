use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use tokio::sync::Semaphore;

use super::{
    AdmittedDelivery, Arc, BoxFut, DispatchError, DriverError, Duration, EpochScope, FOREIGN,
    FOREIGN_SESSION, Fixture, HUB, HandoffFixture, HookCallerScope, HookDecision,
    HookDispatchComposition, HookEvent, HookEventType, HookManager, HookRows, HubRuleSource,
    Instant, LOCAL_SESSION, Mutex, NativeRuleDriver, OffsetDateTime, OwnedHubDriverStore, PROJECT,
    PassProject, Pool, PoolSettings, Release, RouteBackend, RouteLatch, Seen, SessionCoordinator,
    SessionSource, StatusSink, UnboundCompactionReader, UnboundDeferredMaterialization, Uuid,
    WorkerOps, WsRoutes, database, deliver_event, event, hook_definition_reads, json, seed,
    test_processor,
};
use crate::{
    front_door::hook_runtime::{
        observer_host::{ComposedObserverReads, ObserverHost},
        policy::SessionActivation,
    },
    hook_dispatch_composition::DormantHookOwners,
};

#[derive(Default)]
struct ActivationRecorder {
    fixture: Arc<Fixture>,
    before_rules: Mutex<Vec<(Uuid, bool)>>,
}

impl SessionActivation for ActivationRecorder {
    fn reconcile<'a>(
        &'a self,
        _: &'a HookEvent,
        session: Uuid,
        _: Option<Uuid>,
        _: Option<EpochScope>,
        _: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let before_rules = self.fixture.seen.lock().unwrap().is_empty();
            self.before_rules
                .lock()
                .unwrap()
                .push((session, before_rules));
            Ok(())
        })
    }
}

#[test]
fn dormant_dispatch_composes_all_opted_in_owners() -> anyhow::Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    let transcripts = root.join(".codex/sessions");
    std::fs::create_dir_all(&transcripts)?;
    let transcript = transcripts.join(format!("rollout-{LOCAL_SESSION}.jsonl"));
    let failure = json!({
        "timestamp": "2026-07-18T21:00:00Z",
        "type": "response_item",
        "payload": {
            "type": "custom_tool_call_output",
            "call_id": "outer-failed",
            "output": [
                {"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"},
                {"type": "input_text", "text": "Script error:\nexec_command failed: CreateProcess"}
            ]
        }
    });
    std::fs::write(&transcript, format!("{failure}\n"))?;
    let path = transcript.to_str().expect("fixture uses a UTF-8 path");
    let folders = TranscriptFolders::new(&root, None);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dormant-assembly-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let pending = json!({
                "task_tool_bindings": {
                    "codex:failed": {"pending": true, "native_outer_call_id": "outer-failed"}
                }
            });
            {
                let client = pool.get().await?;
                client.execute(
                    "UPDATE sessions SET source = 'codex', transcript_path = $2 WHERE id = $1",
                    &[&LOCAL_SESSION, &path],
                ).await?;
                client.execute(
                    "UPDATE machines SET hostname = 'before-assembly' WHERE id IN ($1, $2)",
                    &[&HUB, &FOREIGN],
                ).await?;
                client.execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&LOCAL_SESSION, &pending],
                ).await?;
            }
            let processor = test_processor(root.clone(), HUB, vec![LOCAL_SESSION]);
            let pulse = ActivityPulse::default();
            let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
            let reads = ComposedObserverReads::new(Arc::clone(&pool), HUB, ObserverHost {
                user_home: root.clone(),
                archive_dir: root.join("archives"),
                transcript_permits: Arc::new(Semaphore::new(1)),
                config,
                native_failures: Default::default(),
            });
            let activation = ActivationRecorder {
                fixture: Arc::new(Fixture {
                    handoff: Some(HandoffFixture {
                        terminals: RouteLatch::new(RouteBackend::Proxy, WsRoutes::Registered)?,
                        route: None,
                        eligible_attempt: None,
                        requested: Mutex::default(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let fixture = &activation.fixture;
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
            let worker = WorkerOps::new(worker_rx);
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
            let mut hook = event(LOCAL_SESSION);
            hook.event_type = HookEventType::BeforeTool;
            hook.source = SessionSource::Codex;
            hook.machine_id = Some(FOREIGN.to_string());
            hook.data.insert("tool_name".into(), json!("Read"));
            hook.data.insert("hostname".into(), json!("from-admitted-hook"));
            hook.data.insert("transcript_path".into(), json!(path));
            hook.metadata.insert("_native_hook_type".into(), json!("PreToolUse"));

            let mut manager = HookManager::default();
            assert_eq!(
                deliver_event(&composition, &mut manager, &mut hook.clone()).await?.decision,
                HookDecision::Allow
            );
            fixture.seen.lock().unwrap().clear();

            for (session, foreign_originator) in [
                (FOREIGN_SESSION, false),
                (LOCAL_SESSION, true),
                (LOCAL_SESSION, false),
            ] {
                let mut delivery_event = hook.clone();
                delivery_event.session_id = session.to_string();
                delivery_event.metadata.insert("_platform_session_id".into(), json!(session));
                if foreign_originator {
                    delivery_event.data.insert("tool_name".into(), json!("mcp__gobby__call_tool"));
                    delivery_event.data.insert("tool_input".into(), json!({"session_id": FOREIGN_SESSION}));
                }
                let response = composition.dispatch_with_owners(
                    &manager,
                    AdmittedDelivery {
                        event: &mut delivery_event,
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
                    DormantHookOwners {
                        processor: &processor,
                        activity_pulse: &pulse,
                        native_bindings: &reads,
                        activation: &activation,
                        transcript_folders: &folders,
                        test_discovery: None,
                    },
                ).await;
                let client = pool.get().await?;
                let pending_binding: bool = client.query_one(
                    "SELECT (variables #>> '{task_tool_bindings,codex:failed,pending}')::boolean
                     FROM session_variables WHERE session_id = $1",
                    &[&LOCAL_SESSION],
                ).await?.try_get(0)?;
                let local_hostname: String = client.query_one(
                    "SELECT hostname FROM machines WHERE id = $1", &[&HUB],
                ).await?.try_get(0)?;
                let foreign_hostname: String = client.query_one(
                    "SELECT hostname FROM machines WHERE id = $1", &[&FOREIGN],
                ).await?.try_get(0)?;
                assert_eq!(foreign_hostname, "before-assembly", "body machine is not authority");
                let effects = (
                    pulse.last(&LOCAL_SESSION.to_string()).is_some(),
                    local_hostname.as_str(),
                    processor.state(LOCAL_SESSION).is_some(),
                    pending_binding,
                    activation.before_rules.lock().unwrap().clone(),
                );
                if session == FOREIGN_SESSION {
                    assert!(matches!(response, Err(DispatchError::CallerScopeRefused)));
                    assert!(fixture.seen.lock().unwrap().is_empty());
                    assert_eq!(effects, (false, "before-assembly", false, true, vec![]));
                } else if foreign_originator {
                    assert_eq!(response?.decision, HookDecision::Block);
                    assert!(fixture.seen.lock().unwrap().is_empty());
                    assert_eq!(
                        effects, (true, "from-admitted-hook", false, true, vec![]),
                        "originator refusal follows pulse and ingress, and precedes transcript and binding reads"
                    );
                } else {
                    assert_eq!(response?.decision, HookDecision::Allow);
                    assert_eq!(
                        *fixture.seen.lock().unwrap(),
                        [
                            Seen::Rule(Some(LOCAL_SESSION), PassProject::Project(PROJECT)),
                            Seen::ReceiptVariable(None),
                            Seen::Handler(json!(LOCAL_SESSION)),
                        ]
                    );
                    assert_eq!(
                        effects,
                        (true, "from-admitted-hook", true, false, vec![(LOCAL_SESSION, true)]),
                        "admitted dispatch must assemble pulse, ingress, transcript, binding and activation"
                    );
                }
            }

            let abandoned: bool = pool.get().await?.query_one(
                "SELECT (variables #>> '{task_tool_bindings,codex:failed,abandoned}')::boolean
                 FROM session_variables WHERE session_id = $1",
                &[&LOCAL_SESSION],
            ).await?.try_get(0)?;
            assert!(abandoned, "the first hook must retire the failed binding");
            let next_bindings = json!({
                "codex:failed": {"pending": false, "abandoned": true, "aliases": ["codex:alias"]},
                "codex:pending": {"pending": true, "native_outer_call_id": "outer-pending"}
            });
            pool.get().await?.execute(
                "UPDATE session_variables SET variables = jsonb_set(variables, '{task_tool_bindings}', $2)
                 WHERE session_id = $1",
                &[&LOCAL_SESSION, &next_bindings],
            ).await?;
            for (execution, early_allow) in [
                ("ordinary", false), ("failed", true), ("alias", true), ("unavailable", true),
            ] {
                if execution == "unavailable" {
                    std::fs::remove_file(&transcript)?;
                }
                fixture.seen.lock().unwrap().clear();
                let mut post = hook.clone();
                post.event_type = HookEventType::AfterTool;
                post.metadata.insert("_native_hook_type".into(), json!("PostToolUse"));
                post.data.insert("verification_execution_id".into(), json!(execution));
                let response = composition.dispatch_with_owners(
                    &manager,
                    AdmittedDelivery {
                        event: &mut post,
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
                    DormantHookOwners {
                        processor: &processor,
                        activity_pulse: &pulse,
                        native_bindings: &reads,
                        activation: &activation,
                        transcript_folders: &folders,
                        test_discovery: None,
                    },
                ).await?;
                assert_eq!(response.decision, HookDecision::Allow);
                let seen = fixture.seen.lock().unwrap();
                if early_allow {
                    assert!(
                        seen.is_empty(),
                        "{execution} Codex post must stop before rules or handler effects: {seen:?}"
                    );
                } else {
                    assert!(
                        seen.contains(&Seen::Handler(json!(LOCAL_SESSION))),
                        "ordinary post must reach the handler: {seen:?}"
                    );
                }
            }
            Ok(())
        })
}
