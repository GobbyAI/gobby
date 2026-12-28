use std::collections::VecDeque;
use std::path::PathBuf;

use axum::http::{HeaderMap, Method, StatusCode};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_runtime::{config::ActiveState, secrets::SecretError};
use gobby_workflows::{
    engine::{
        FactReads,
        driver::{DriverInput, OutcomeSnapshot, RuleDriver},
        observers::Read,
        pass::Outcome,
    },
    seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest},
};
use serde_json::Value;

use super::{
    Arc, BoxFut, DispatchError, DriverError, DriverOutcome, Duration, EpochScope, FOREIGN_SESSION,
    Fixture, HUB, HandlerError, HookDecision, HookDispatchComposition, HookEvent, HookEventType,
    HookHandlers, HookManager, HookResponse, HookRows, LOCAL_SESSION, Mutex, PROJECT, PassProject,
    Pool, PoolSettings, SessionCoordinator, StatusSink, UnboundCompactionReader,
    UnboundDeferredMaterialization, Uuid, WorkerOps, database, deliver_event, event, json, seed,
};
use crate::hook_fact_reads::{HookFactReads, StopConfirmationSettings};

const ENDPOINT: &str = "http://127.0.0.1:9000/v1/chat/completions";
const MODEL: &str = "fixture-stop-model";
const MESSAGE: &str = "The build failed. Should I fix it?";
const INSTRUCTION: &str = "Check the build.";

/// The default settings with one candidate model.
fn settings(candidate: &str) -> StopConfirmationSettings {
    StopConfirmationSettings {
        candidates: vec![candidate.into()],
        ..StopConfirmationSettings::default()
    }
}

struct StopTransport {
    replies: Mutex<VecDeque<&'static str>>,
    requests: Mutex<Vec<HostRequest>>,
    fake_agy: Option<PathBuf>,
}

impl AiHost for StopTransport {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.requests.lock().unwrap().push(request);
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected AI request");
        Box::pin(async move {
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": reply}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the fixture uses a configured HTTP endpoint")
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        self.fake_agy.clone().filter(|_| name == "agy")
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for StopTransport {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the keyless endpoint has no sealed credentials")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn generation(host: &Arc<StopTransport>) -> anyhow::Result<Arc<TextGenerationService>> {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.generation.endpoints.fixture-stop.api_base": "http://127.0.0.1:9000/v1",
            "ai.generation.endpoints.fixture-stop.model": MODEL,
            "ai.generation.endpoints.fixture-stop.protocol": "openai-compatible"
        },
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {}
    }))?;
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "typed-stop-fixture",
    )
    .map_err(|error| anyhow::anyhow!("invalid typed Stop fixture configuration: {error:?}"))?;
    let (_publisher, config) = tokio::sync::watch::channel(Some(Arc::new(config)));
    let state = AiState::new(config, host.clone(), host.clone());
    Ok(Arc::new(TextGenerationService::new(state)))
}

struct NoNode;

impl NodeCheckoutBackend for NoNode {
    fn read(&mut self, _: Uuid, _: NodeRequest) -> Result<NodeReply, NodeReadError> {
        panic!("typed confirmation must not open a node checkout")
    }
}

struct StopHandler;

impl HookHandlers for StopHandler {
    fn has_handler(&self, kind: HookEventType) -> bool {
        kind == HookEventType::Stop
    }

    fn handle_session_start<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("the fixture handles Stop only")
    }

    fn handle_session_end<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("the fixture handles Stop only")
    }

    fn handle_event<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async { Ok(HookResponse::default()) })
    }
}

struct ConfirmationProbe {
    pool: Arc<Pool>,
    generation: Option<Arc<TextGenerationService>>,
    verdicts: Mutex<Vec<Read<bool>>>,
}

impl RuleDriver for ConfirmationProbe {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            assert_eq!(input.event.event_type, HookEventType::Stop);
            assert_eq!(input.session_id, Some(LOCAL_SESSION));
            assert_eq!(input.project, PassProject::Project(PROJECT));
            assert_eq!(input.checkout_origin, EpochScope::Local);
            let reads = HookFactReads::new(
                self.pool.clone(),
                input.checkout_origin,
                PROJECT,
                LOCAL_SESSION,
                Some(HUB),
                input.deadline,
                || NoNode,
            );
            let reads = if let Some(generation) = &self.generation {
                reads.with_stop_confirmation(
                    generation.clone(),
                    settings(&format!("endpoint:fixture-stop/{MODEL}")),
                )
            } else {
                reads
            };
            let verdict = reads.confirm_found_work_shirk(MESSAGE, INSTRUCTION).await;
            self.verdicts.lock().unwrap().push(verdict);
            Ok(DriverOutcome {
                response: HookResponse::default(),
                eager_changes: Default::default(),
                staged_effects: Default::default(),
                outcome: Outcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::default()
    }
}

#[test]
fn dormant_stop_dispatch_reads_typed_ai_confirmation() -> anyhow::Result<()> {
    let database = database()?;
    let host = Arc::new(StopTransport {
        replies: Mutex::new(VecDeque::from([
            r#"{"block":true,"reason":"fixture"}"#,
            r#"{"block":false,"reason":"fixture"}"#,
            r#"{"block":"true","reason":"fixture"}"#,
        ])),
        requests: Mutex::new(Vec::new()),
        fake_agy: None,
    });
    let service = generation(&host)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-typed-stop-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let fixture = Fixture::default();
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_sender, receiver) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(receiver);
            let mut probe = ConfirmationProbe {
                pool: pool.clone(),
                generation: None,
                verdicts: Mutex::new(Vec::new()),
            };
            let mut manager = HookManager::default();
            for configured in [false, true] {
                probe.generation = configured.then(|| service.clone());
                let composition = HookDispatchComposition {
                    mcp_registry: None,
                    pool: &pool,
                    rows: &rows,
                    coordinator: &coordinator,
                    hub_machine: HUB,
                    project: PassProject::Project(PROJECT),
                    worker: &worker,
                    remaining_preparation: &fixture,
                    receipt_inbox: None,
                    terminal: &fixture,
                    refs: None,
                    project_reads: &fixture,
                    health: &fixture,
                    transcript: &UnboundCompactionReader,
                    deferred: &UnboundDeferredMaterialization,
                    handlers: &StopHandler,
                    rules: &probe,
                    observers: &fixture,
                    webhooks: &fixture,
                };
                if configured {
                    let mut refused = event(FOREIGN_SESSION);
                    refused.event_type = HookEventType::Stop;
                    assert!(matches!(
                        deliver_event(&composition, &mut manager, &mut refused).await,
                        Err(DispatchError::CallerScopeRefused)
                    ));
                    assert_eq!(*probe.verdicts.lock().unwrap(), [Read::Unavailable]);
                }
                assert!(host.requests.lock().unwrap().is_empty());
                for _ in 0..if configured { 3 } else { 1 } {
                    let mut stop = event(LOCAL_SESSION);
                    stop.event_type = HookEventType::Stop;
                    let response = deliver_event(&composition, &mut manager, &mut stop).await?;
                    assert_eq!(response.decision, HookDecision::Allow);
                }
            }
            assert_eq!(
                *probe.verdicts.lock().unwrap(),
                [
                    Read::Unavailable,
                    Read::Available(true),
                    Read::Available(false),
                    Read::Unavailable
                ]
            );
            let requests = host.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            let prompt =
                format!("USER INSTRUCTION:\n{INSTRUCTION}\n\nFINAL ASSISTANT MESSAGE:\n{MESSAGE}");
            for request in requests.iter() {
                assert_eq!(request.method, Method::POST);
                assert_eq!(request.url, ENDPOINT);
                let body: Value = serde_json::from_slice(&request.body)?;
                assert_eq!(body["model"], MODEL);
                assert_eq!(body["messages"][1]["content"], prompt);
            }
            Ok(())
        })
}

#[cfg(unix)]
#[tokio::test]
async fn stop_confirmation_cleans_up_a_slow_cli_before_returning() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    let dir = tempfile::tempdir()?;
    let executable = dir.path().join("agy");
    let pid_file = dir.path().join("started.pid");
    std::fs::write(
        &executable,
        "#!/bin/sh\ntrap '' TERM\nprintf '%s\\n' \"$$\" > \"${0%/*}/started.pid\"\nexec /bin/sleep 30\n",
    )?;
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
    let generation = generation(&Arc::new(StopTransport {
        replies: Mutex::new(VecDeque::new()),
        requests: Mutex::new(Vec::new()),
        fake_agy: Some(executable),
    }))?;
    let pool = Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-typed-stop-cli-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let confirmation = |deadline| {
        HookFactReads::new(
            pool.clone(),
            EpochScope::Local,
            PROJECT,
            LOCAL_SESSION,
            Some(HUB),
            deadline,
            || NoNode,
        )
        .with_stop_confirmation(generation.clone(), settings("agy/gemini-3.7-flash"))
    };
    let too_short = confirmation(Instant::now() + Duration::from_secs(1));
    assert_eq!(
        too_short
            .confirm_found_work_shirk(MESSAGE, INSTRUCTION)
            .await,
        Read::Unavailable
    );
    assert!(
        !pid_file.exists(),
        "insufficient cleanup time must skip launch"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let reads = confirmation(deadline);
    assert_eq!(
        reads.confirm_found_work_shirk(MESSAGE, INSTRUCTION).await,
        Read::Unavailable
    );
    assert!(
        Instant::now() < deadline,
        "cleanup must finish before the hook cutoff"
    );
    let pid: u32 = std::fs::read_to_string(pid_file)
        .expect("slow synthetic provider must launch before confirmation times out")
        .trim()
        .parse()?;
    let live = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .output()?;
    assert!(
        live.stdout.is_empty(),
        "TERM-resistant synthetic provider still exists"
    );
    Ok(())
}
