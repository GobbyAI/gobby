//! The serving owner must retire its published Chat runtime before giving up the lease.

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, ensure};
use gobby_chat::caller_turn::CallerTurn;
use gobby_chat::hosts::{ProviderHost, StopOutcome};
use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use gobby_chat::turn_output::{TurnOutput, TurnStreamError};
use gobby_chat::ws_config::LiveConfig;
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_turn::{
    TurnChunk, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnRequest, TurnSession,
};
use gobby_core::admission::Caller;
use gobby_core::bootstrap::{
    DEFAULT_BIND_HOST, DEFAULT_LEASE_HEARTBEAT_TIMEOUT, FrontDoorBootstrap, HubDatabaseBootstrap,
    RunMode,
};
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use tokio::sync::Notify;

use super::*;
use crate::family_start::ProcessFamilies;
use crate::front_door::routes::terminal_route_latch;
use crate::lease::{ActiveDaemonLease, NamedLock};
use crate::state::RuntimeState;

mod lease_loss;
mod owned_provider;

#[derive(Default)]
struct RetriedProviderStop {
    calls: AtomicUsize,
    started: Notify,
    try_again: Notify,
    retry_started: Notify,
    confirm: Notify,
}

impl ProviderHost for RetriedProviderStop {
    fn stop<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                self.started.notify_one();
                self.try_again.notified().await;
                return Err("fixture stop requires a retry".into());
            }
            self.retry_started.notify_one();
            self.confirm.notified().await;
            Ok(StopOutcome::Stopped)
        })
    }
}

#[tokio::test]
async fn default_provider_stop_survives_the_cutoff_and_retries_before_readmission() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut supervisor = BackendSupervisor::with_runner(
        None,
        claim(home.path()),
        BackendConfig::from_command_json(home.path(), None)?,
        RunnerMode::Rust,
    )
    .without_child();
    let provider = Arc::new(RetriedProviderStop::default());
    let probe = Arc::new(ChatProbe {
        provider: Some(provider.clone()),
        ..ChatProbe::probe(supervisor.stop_control())
    });
    let runtime = probe.runtime();
    supervisor.bind_chat(runtime.clone(), None);
    supervisor.start_serving_chat();
    let now = tokio::time::Instant::now();
    let budget = StopBudget {
        teardown: now + crate::lifecycle::stop::budget::TEARDOWN + Duration::from_millis(150),
        ..StopBudget::starting(now)
    };
    tokio::time::timeout(
        Duration::from_secs(3),
        supervisor.retire_serving_chat(Some(budget), false),
    )
    .await
    .context("serving waited past the cutoff for the default provider stop")?;
    tokio::time::timeout(WAIT, provider.started.notified()).await?;
    supervisor.finish_serving_chat().await;
    supervisor.start_serving_chat();
    ensure!(
        runtime.intake_is_closed(),
        "Chat reopened before the first stop"
    );
    provider.try_again.notify_one();
    tokio::time::timeout(WAIT, provider.retry_started.notified()).await?;
    ensure!(runtime.intake_is_closed(), "Chat reopened before the retry");
    provider.confirm.notify_one();
    tokio::time::timeout(WAIT, async {
        while runtime.intake_is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("Chat stayed closed after the default provider confirmed")?;
    Ok(())
}

const SESSION: &str = "82596b93-1331-4761-aae4-0ada25ab8b24";
const PROJECT: &str = "c7b4b961-f4be-4f73-9894-83db7f9a1684";
const CONVERSATION: &str = "retirement-fixture";
const PENDING: &str = "pending-retirement-fixture";
const PENDING_SESSION: &str = "d3ba4dc0-d156-46b6-811e-04f610daccaf";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
enum ChatStep {
    SessionEnd {
        session: String,
        data: Map<String, Value>,
        stop_committed: bool,
    },
    ProviderEnded {
        session: String,
        reason: TurnEnd,
    },
}

struct ChatProbe {
    steps: Mutex<Vec<ChatStep>>,
    control: StopControl,
    provider_ended: Notify,
    fenced: Option<Arc<lease_loss::FencedChat>>,
    provider: Option<Arc<dyn ProviderHost>>,
    acp_receipt_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl ChatProbe {
    fn new(control: StopControl) -> Arc<Self> {
        Arc::new(Self::probe(control))
    }

    fn probe(control: StopControl) -> Self {
        Self {
            steps: Mutex::new(Vec::new()),
            control,
            provider_ended: Notify::new(),
            fenced: None,
            provider: None,
            acp_receipt_gate: None,
        }
    }

    fn runtime(self: &Arc<Self>) -> Arc<ChatRuntime> {
        let runtime = ChatRuntime::default()
            .with_turn_host(self.clone())
            .with_lifecycle(self.clone());
        runtime.register_conversation(
            CONVERSATION.into(),
            LiveConversation {
                project_id: PROJECT.into(),
                session_id: SESSION.into(),
                last_activity: chrono::Utc::now(),
            },
        );
        Arc::new(runtime)
    }

    fn assert_committed_end(&self) {
        assert_eq!(
            *self.steps.lock().unwrap(),
            [
                ChatStep::SessionEnd {
                    session: SESSION.into(),
                    data: Map::new(),
                    stop_committed: true,
                },
                ChatStep::ProviderEnded {
                    session: SESSION.into(),
                    reason: TurnEnd::Reset,
                },
            ]
        );
    }
}

impl TurnHost for ChatProbe {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            let session = match conversation {
                CONVERSATION => SESSION,
                PENDING => PENDING_SESSION,
                _ => return Ok(None),
            };
            Ok(Some(TurnIdentity {
                conversation_id: conversation.into(),
                project_id: PROJECT.into(),
                session_id: session.into(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            if let Some(fenced) = &self.fenced
                && request.target.conversation_id == PENDING
            {
                fenced.preparing.notify_one();
                fenced.allow_prepare.notified().await;
            }
            Ok(TurnSession {
                config: LiveConfig::default(),
                message_id: format!("answer-{}", request.request_id),
                session_ref: request.target.session_id.clone(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            if let Some(fenced) = &self.fenced {
                fenced
                    .save_answer(request)
                    .await
                    .map_err(|error| fenced.record_write_failure(error))?;
            }
            output
                .chunk(TurnChunk {
                    content: format!("answer: {}", request.content),
                    content_blocks: Vec::new(),
                })
                .await
                .map_err(|_| TurnStreamError::OutputClosed)?;
            Ok(TurnCompletion {
                sdk_session_id: "fixture-session".into(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(provider) = &self.provider {
                provider.stop(target).await?;
            }
            self.steps.lock().unwrap().push(ChatStep::ProviderEnded {
                session: target.session_id.clone(),
                reason,
            });
            self.provider_ended.notify_one();
            Ok(())
        })
    }

    fn end_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: tokio::time::Instant,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(provider) = &self.provider {
                provider.stop_serving(target, deadline).await?;
            }
            if let Some((ready, release)) = &self.acp_receipt_gate {
                ready.notify_one();
                release.notified().await;
            }
            self.steps.lock().unwrap().push(ChatStep::ProviderEnded {
                session: target.session_id.clone(),
                reason: TurnEnd::Reset,
            });
            self.provider_ended.notify_one();
            Ok(())
        })
    }
}

impl LifecyclePort for ChatProbe {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: std::time::Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            if event == LifecycleEvent::SessionEnd {
                self.steps.lock().unwrap().push(ChatStep::SessionEnd {
                    session: session.session_id.to_string(),
                    data,
                    stop_committed: self.control.exit_intent().borrow().is_some(),
                });
            }
            LifecyclePass {
                decision: LifecycleDecision::NoDecision,
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _: &'a mut PromptDelivery,
        _: std::time::Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct Frames(Mutex<Vec<Value>>);

impl WsSender for Frames {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        if let WsFrame::Text(text) = frame {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::from_str(&text).unwrap());
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

async fn send(runtime: &ChatRuntime, request_id: &str) -> Result<Vec<Value>> {
    send_to(runtime, CONVERSATION, request_id).await
}

async fn send_to(
    runtime: &ChatRuntime,
    conversation_id: &str,
    request_id: &str,
) -> Result<Vec<Value>> {
    let frames = Arc::new(Frames::default());
    runtime
        .run_caller_turn(
            &Caller::BreakGlass,
            CallerTurn {
                conversation_id: conversation_id.into(),
                request_id: request_id.into(),
                content: request_id.into(),
                ..CallerTurn::default()
            },
            frames.clone(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("fixture chat handler failed: {error:?}"))?;
    let frames = std::mem::take(&mut *frames.0.lock().unwrap());
    Ok(frames)
}

async fn serve(
    supervisor: BackendSupervisor,
    home: &Path,
    runtime: Arc<ChatRuntime>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    serve_with_lease(supervisor, home, runtime, shutdown, None).await
}

async fn serve_with_lease(
    supervisor: BackendSupervisor,
    home: &Path,
    runtime: Arc<ChatRuntime>,
    shutdown: watch::Receiver<bool>,
    binding: Option<(Arc<NamedLock<ActiveDaemonLease>>, Arc<Pool>)>,
) -> Result<()> {
    let (lease, pool) = binding.unzip();
    let state = RuntimeState {
        mode: RunMode::Standalone,
        lease,
        lease_state: None,
        backend: supervisor.subscribe(),
        backend_wait: supervisor.subscribe_wait(),
        write_token: supervisor.config.write_token.clone(),
        terminal_route: Default::default(),
    };
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::default();
    extensions.insert_shared(runtime);
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let families = ProcessFamilies {
        ctx,
        activation: Vec::new(),
        config_read: true,
        start_warnings: Vec::new(),
    };
    let bootstrap = HubDatabaseBootstrap {
        mode: RunMode::Standalone,
        hub_daemon_url: None,
        hub_cert: None,
        database_url: None,
        api_key: None,
        daemon_url: None,
        bind_host: DEFAULT_BIND_HOST.to_owned(),
        daemon_port: 0,
        websocket_port: 0,
        ui_port: 0,
        lease_heartbeat_timeout: DEFAULT_LEASE_HEARTBEAT_TIMEOUT,
        front_door: FrontDoorBootstrap::default(),
    };
    let terminals = terminal_route_latch(&bootstrap.front_door.routes)?;
    state
        .run(
            supervisor,
            shutdown,
            bootstrap,
            terminals,
            home.to_owned(),
            (families, Default::default()),
            None,
        )
        .await
}

#[tokio::test]
async fn committed_stop_retires_chat_in_a_no_worker_owner() -> Result<()> {
    let home = tempfile::tempdir()?;
    let config = BackendConfig::from_command_json(home.path(), None)?;
    let supervisor =
        BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
            .without_child();
    let mut status = supervisor.subscribe();
    let control = supervisor.stop_control();
    let probe = ChatProbe::new(control.clone());
    let runtime = probe.runtime();
    let (_shutdown, stopped) = watch::channel(false);
    let serving = serve(supervisor, home.path(), runtime.clone(), stopped);
    let operator = async {
        status
            .wait_for(|status| matches!(status, BackendStatus::Stopped))
            .await
            .context("the childless owner must start")?;
        commit(&control, http_stop());
        Ok(())
    };
    tokio::time::timeout(WAIT, async { tokio::try_join!(serving, operator) }).await??;

    probe.assert_committed_end();
    assert!(runtime.conversation(CONVERSATION).is_none());
    assert!(send(&runtime, "late").await?.iter().any(|frame| {
        frame["type"] == "error"
            && frame["request_id"] == "late"
            && frame["message"] == "Chat is shutting down"
    }));
    Ok(())
}

#[tokio::test]
async fn committed_stop_retires_chat_while_the_worker_is_draining() -> Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = stop_supervisor(home.path(), &json!({"on_sigterm": "ignore"}))
        .with_worker_wait(Duration::from_secs(3));
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let control = supervisor.stop_control();
    let probe = ChatProbe::new(control.clone());
    let runtime = probe.runtime();
    let (_shutdown, stopped) = watch::channel(false);
    let serving = serve(supervisor, home.path(), runtime.clone(), stopped);
    let operator = async {
        ensure!(
            attached(&ops, home.path()).await,
            "the fixture worker must start"
        );
        commit(&control, http_stop());
        tokio::time::timeout(Duration::from_secs(2), probe.provider_ended.notified())
            .await
            .context("Chat provider must stop during the worker wait")?;
        ensure!(
            !matches!(*status.borrow(), BackendStatus::Stopped),
            "the provider should end before the worker"
        );
        Ok(())
    };
    let (owner, observed) =
        tokio::time::timeout(WAIT, async { tokio::join!(serving, operator) }).await?;
    observed?;
    owner?;
    probe.assert_committed_end();
    Ok(())
}

#[tokio::test]
async fn restarting_only_the_worker_keeps_the_live_chat_available() -> Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = stop_supervisor(home.path(), &json!({}));
    let ops = supervisor.worker_ops();
    let control = supervisor.stop_control();
    let probe = ChatProbe::new(control.clone());
    let runtime = probe.runtime();
    let life = Lifetime::new();
    let serving = serve(
        supervisor,
        home.path(),
        runtime.clone(),
        life.shutdown.subscribe(),
    );
    let operator = async {
        ensure!(
            attached(&ops, home.path()).await,
            "the fixture worker must start"
        );
        commit(&control, http_restart(false));
        ensure!(
            respawned(&life, &ops, home.path()).await,
            "the worker restart must keep the serving owner"
        );
        assert!(probe.steps.lock().unwrap().is_empty());
        assert_eq!(
            runtime.conversation(CONVERSATION).unwrap().session_id,
            SESSION
        );
        assert!(send(&runtime, "after-respawn").await?.iter().any(|frame| {
            frame["type"] == "chat_stream" && frame["content"] == "answer: after-respawn"
        }));
        commit(&control, http_stop());
        Ok(())
    };
    // Two worker starts can pass `WAIT` on a loaded host.
    let bound = Duration::from_secs(30);
    tokio::time::timeout(bound, async { tokio::try_join!(serving, operator) }).await??;
    Ok(())
}
