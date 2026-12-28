//! Pair A. These fakes stop at the provider and storage boundaries.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::launch::{LaunchHistory, SandboxPolicy, SandboxSnapshot};
use super::ports::StoredChat;
use super::*;
use crate::caller_turn::CallerTurn;
use crate::turn_hooks::{ToolCall, ToolGate, ToolRefusal};
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_decisions::{ChatDecision, PlanDecision, ToolDecision};
use crate::ws_heartbeat::ChatRuntime;
use crate::ws_reconnect::ReconnectPlan;
use crate::ws_turn::TurnChunk;

#[cfg(unix)]
mod acp;
mod interactions;
mod lifecycle;
mod preparation;
#[path = "tests/provider_mode.rs"]
mod provider_mode;
mod recipients;
mod retirement;
#[path = "tests/relaunch.rs"]
mod relaunch;
pub(super) mod storage;
#[cfg(unix)]
pub(super) mod watchdog_fixture;

const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const PROJECT: &str = "33333333-0000-4000-8000-000000000001";
const ID: &str = "shared";
const TURN: &str = "first";
const SECRET: &str = "private-fixture-text";
const WAIT: Duration = Duration::from_secs(2);
const APPROVAL_SPLIT: &str = "approval-split";

fn target() -> TurnIdentity {
    TurnIdentity {
        conversation_id: ID.into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
    }
}

fn request(provider: &str) -> TurnRequest {
    TurnRequest {
        target: target(),
        request_id: TURN.into(),
        message_id: None,
        provider: Some(provider.into()),
        model: None,
        content: SECRET.into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    }
}

#[derive(Default)]
struct Output(Mutex<Vec<Value>>);

impl WsSender for Output {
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

#[derive(Default)]
struct Fake {
    system_prompt_override: Mutex<Option<String>>,
    normal_mode: AtomicBool,
    provider_mode_context: AtomicBool,
    mode_gate_results: Mutex<Vec<provider_mode::ObservedGate>>,
    provider_mode_ready: Notify,
    resume_mode_probe: Notify,
    calls: Mutex<Vec<String>>,
    rules: Mutex<Option<Value>>,
    row: Mutex<Option<TurnIdentity>>,
    teardowns: Mutex<Vec<(TurnEnd, TurnIdentity)>>,
    extra_row: Mutex<Option<TurnIdentity>>,
    root: Mutex<Option<PathBuf>>,
    launch_resume_id: Mutex<Option<String>>,
    missing: AtomicBool,
    ended: AtomicBool,
    read_failed: AtomicBool,
    activation_failed: AtomicBool,
    persist_failed: AtomicBool,
    panic_persist: AtomicBool,
    interrupt_failed: AtomicBool,
    stop_failed: AtomicBool,
    already_gone: AtomicBool,
    switch_hosts: Mutex<std::sync::Weak<ChatHosts>>,
    switch_failed: AtomicBool,
    report_failed: AtomicBool,
    stream_failed: AtomicBool,
    completion: Mutex<Option<TurnCompletion>>,
    hold_stop: AtomicBool,
    hold_interrupt: AtomicBool,
    hold_persist: AtomicBool,
    hold_start: AtomicBool,
    hold_next_read: AtomicBool,
    record_preparation_modes: AtomicBool,
    refuse_mode_sync: AtomicBool,
    refuse_mode_persist: AtomicBool,
    hold_mode_persist: AtomicBool,
    mode_persisting: Notify,
    resume_mode_persist: Notify,
    refuse_next_start: AtomicBool,
    persisted_mode: Mutex<Option<ChatMode>>,
    mode_writes: Mutex<Vec<(Caller, String, ChatMode)>>,
    launch_modes: Mutex<Vec<ChatMode>>,
    prompt_modes: Mutex<Vec<(String, ChatMode)>>,
    hold_switch: AtomicBool,
    wrong_provider: AtomicBool,
    stopped_provider: Mutex<Option<&'static str>>,
    starting: Notify,
    reading: Notify,
    resume_read: Notify,
    resume_start: Notify,
    switching: Notify,
    resume_switch: Notify,
    preparation_ended: Notify,
    plan_mode: AtomicBool,
    hold_plan_timeout: AtomicBool,
    reporting_plan_timeout: Notify,
    resume_plan_timeout: Notify,
    prompts: Mutex<Vec<String>>,
    stream_callbacks: Mutex<Option<Callbacks>>,
    started: Notify,
    finish: Notify,
    interrupted: Notify,
    resume_interrupt: Notify,
    stopped: Notify,
    resume_stop: Notify,
    persisting: Notify,
    resume_persist: Notify,
}

impl Fake {
    fn mode(&self) -> ChatMode {
        if let Some(mode) = *self.persisted_mode.lock().unwrap() {
            mode
        } else if self.normal_mode.load(Ordering::SeqCst) {
            ChatMode::Normal
        } else if self.plan_mode.load(Ordering::SeqCst) {
            ChatMode::Plan
        } else {
            ChatMode::Bypass
        }
    }

    fn record(&self, call: &str) {
        self.calls.lock().unwrap().push(call.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl HostPorts for Fake {
    fn launch<'a>(
        &'a self,
        _provider: &'a str,
        _request: &'a TurnRequest,
        row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async move {
            Ok(ProviderLaunch {
                cwd: row.project_root.clone().unwrap_or_else(std::env::temp_dir),
                workspace_generation: row.config.workspace_generation,
                model: row.model.clone(),
                reasoning_effort: None,
                permission_mode: row.config.mode,
                sandbox: SandboxSnapshot {
                    policy_hash: "fixture-policy".into(),
                    policy: SandboxPolicy::Disabled,
                },
                daemon_port: 1,
                websocket_port: 2,
                provider_resume_id: self.launch_resume_id.lock().unwrap().clone(),
                session_ref: None,
                source_session_id: None,
                history: LaunchHistory::None,
                system_prompt_override: self.system_prompt_override.lock().unwrap().clone(),
                agy_hook_proof: None,
            })
        })
    }

    fn read<'a>(
        &'a self,
        conversation: &'a str,
        hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            self.record("read");
            if self.hold_next_read.swap(false, Ordering::SeqCst) {
                self.reading.notify_one();
                self.resume_read.notified().await;
            }
            if self.read_failed.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            if self.missing.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let target = if conversation == ID {
                let row = self.row.lock().unwrap().clone().unwrap_or_else(target);
                if hint.is_some_and(|id| id != SESSION && id != row.session_id) {
                    return Ok(None);
                }
                row
            } else {
                let Some(row) = self.extra_row.lock().unwrap().clone() else {
                    return Ok(None);
                };
                if conversation != row.conversation_id
                    || hint.is_some_and(|id| id != row.session_id)
                {
                    return Ok(None);
                }
                row
            };
            Ok(Some(StoredChat {
                target,
                config: LiveConfig {
                    provider: Some("claude".into()),
                    mode: self.mode(),
                    ..LiveConfig::default()
                },
                model: Some("old".into()),
                project_root: self.root.lock().unwrap().clone(),
                approved_tools: vec!["stored".into()],
                ended: self.ended.load(Ordering::SeqCst),
                cleared_external_id: None,
            }))
        })
    }

    fn activate<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            self.record("activate");
            if self.activation_failed.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            self.ended.store(false, Ordering::SeqCst);
            Ok(true)
        })
    }

    fn clear<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            self.teardowns
                .lock()
                .unwrap()
                .push((TurnEnd::Clear, target.clone()));
            Ok(true)
        })
    }

    fn expire<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            self.teardowns
                .lock()
                .unwrap()
                .push((TurnEnd::Delete, target.clone()));
            Ok(true)
        })
    }

    fn persist_approval<'a>(
        &'a self,
        target: &'a TurnIdentity,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            assert_eq!(
                target,
                &self
                    .row
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(crate::hosts::tests::target)
            );
            self.record(&format!("persist {key}"));
            self.persisting.notify_one();
            assert!(
                !self.panic_persist.load(Ordering::SeqCst),
                "fixture persistence panic"
            );
            if self.hold_persist.load(Ordering::SeqCst) {
                self.resume_persist.notified().await;
            }
            if self.persist_failed.load(Ordering::SeqCst) || self.ended.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            self.record("persisted");
            Ok(())
        })
    }

    fn global_rules(&self) -> Option<Value> {
        self.rules.lock().unwrap().clone()
    }

    fn set_context_route<'a>(
        &'a self,
        _: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.record(&format!("route {model}"));
            Ok(())
        })
    }

    fn plan_timed_out<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.record("plan_approval_timed_out");
            if self.hold_plan_timeout.load(Ordering::SeqCst) {
                self.reporting_plan_timeout.notify_one();
                self.resume_plan_timeout.notified().await;
            }
            if self.report_failed.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            Ok(())
        })
    }
}

struct Provider(&'static str, Arc<Fake>);

struct PreparationEnded<'a>(&'a Notify);

impl Drop for PreparationEnded<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl ProviderHost for Provider {
    fn mode_context(
        &self,
        mode: ChatMode,
        approved: bool,
        feedback: Option<&str>,
    ) -> Option<String> {
        let custom = self.1.provider_mode_context.load(Ordering::SeqCst);
        if custom && mode == ChatMode::Normal {
            return Some("Provider mode instructions".into());
        }
        let mut context = super::interactions::managed_mode_context(mode, approved, feedback)?;
        if custom {
            context.push_str(provider_mode::PLAN_CONTEXT_MARKER);
        }
        Some(context)
    }

    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            self.1.record(&format!("start {}", self.0));
            let track_mode = self.1.record_preparation_modes.load(Ordering::SeqCst);
            if track_mode {
                self.1
                    .launch_modes
                    .lock()
                    .unwrap()
                    .push(launch.permission_mode);
            }
            if let Some(effort) = launch.reasoning_effort.as_deref() {
                self.1.record(&format!("effort {effort}"));
            }
            if let Some(resume_id) = launch.provider_resume_id.as_deref() {
                self.1.record(&format!("resume {resume_id}"));
            }
            if self.1.hold_start.load(Ordering::SeqCst) {
                let _ended = PreparationEnded(&self.1.preparation_ended);
                self.1.starting.notify_one();
                self.1.resume_start.notified().await;
            }
            if self.1.refuse_next_start.swap(false, Ordering::SeqCst) {
                return Err("fixture launch refused".into());
            }
            Ok(TurnSession {
                config: LiveConfig {
                    provider: Some(if self.1.wrong_provider.load(Ordering::SeqCst) {
                        "codex".into()
                    } else {
                        self.0.into()
                    }),
                    mode: if track_mode {
                        launch.permission_mode
                    } else {
                        self.1.mode()
                    },
                    ..LiveConfig::default()
                },
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| "message".into()),
                session_ref: "#1".into(),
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
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            self.1.record(&format!("stream {}", request.request_id));
            let hooks = callbacks
                .hooks(&request.request_id)
                .expect("active turn hooks");
            if self.1.record_preparation_modes.load(Ordering::SeqCst) {
                let (mode, _) = hooks.mode().expect("live turn mode");
                self.1
                    .prompt_modes
                    .lock()
                    .unwrap()
                    .push((request.request_id.clone(), mode));
            }
            let track_prompt = self.1.plan_mode.load(Ordering::SeqCst)
                || self.1.provider_mode_context.load(Ordering::SeqCst);
            self.1
                .prompts
                .lock()
                .unwrap()
                .push(request.injected_context.clone().unwrap_or_default());
            *self.1.stream_callbacks.lock().unwrap() = Some(callbacks.clone());
            self.1.started.notify_one();
            if request.request_id == APPROVAL_SPLIT {
                output
                    .chunk(TurnChunk {
                        content: "before decision".into(),
                        content_blocks: Vec::new(),
                    })
                    .await
                    .map_err(|_| TurnStreamError::OutputClosed)?;
                callbacks
                    .plan(APPROVAL_SPLIT, "split-plan", interactions::plan())
                    .await
                    .map_err(|_| TurnStreamError::Internal)?;
                output
                    .chunk(TurnChunk {
                        content: String::new(),
                        content_blocks: vec![json!({"type": "text", "content": "after decision"})],
                    })
                    .await
                    .map_err(|_| TurnStreamError::OutputClosed)?;
                output
                    .chunk(TurnChunk {
                        content: "continued after decision".into(),
                        content_blocks: Vec::new(),
                    })
                    .await
                    .map_err(|_| TurnStreamError::OutputClosed)?;
            }
            if let Some(probe) = provider_mode::Probe::from_request(&request.request_id) {
                provider_mode::drive(probe, &self.1, output, &callbacks, &request.request_id)
                    .await?;
            }
            if request.request_id == interactions::APPROVAL_ORDER {
                interactions::drive_approval_order(output, &callbacks).await?;
            }
            if request.request_id == interactions::UNDECIDED_APPROVAL {
                interactions::drive_undecided_approval(output, &callbacks).await?;
            }
            if request.request_id == interactions::FLAGGED_APPROVAL {
                interactions::drive_flagged_approval(output, &callbacks).await?;
            }
            if request.request_id == interactions::REPLACED_INPUT_APPROVAL {
                interactions::drive_replaced_input(output, &callbacks, &self.1).await?;
            }
            if request.request_id == lifecycle::ORPHAN_CANCEL {
                lifecycle::emit_orphan_before_stop(output).await?;
            }
            if request.request_id == storage::PANIC_AFTER_OUTPUT {
                lifecycle::emit_orphan_before_stop(output).await?;
                std::panic::resume_unwind(Box::new(storage::PANIC_PAYLOAD));
            }
            self.1.finish.notified().await;
            if self.1.stream_failed.load(Ordering::SeqCst) {
                return Err(TurnStreamError::Internal);
            }
            if track_prompt {
                callbacks
                    .prompt_delivered(&request.request_id)
                    .await
                    .map_err(|_| TurnStreamError::Internal)?;
            }
            Ok(self
                .1
                .completion
                .lock()
                .unwrap()
                .take()
                .unwrap_or(TurnCompletion {
                    sdk_session_id: "fixture-sdk".into(),
                    tool_calls_count: 0,
                    usage: None,
                    context_window: None,
                    duration_ms: None,
                }))
        })
    }

    fn interrupt<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.1.record("interrupt");
            self.1.interrupted.notify_one();
            if self.1.hold_interrupt.load(Ordering::SeqCst) {
                self.1.resume_interrupt.notified().await;
            }
            if self.1.interrupt_failed.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            Ok(())
        })
    }

    fn switch_model<'a>(
        &'a self,
        _: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.1.record(&format!("switch {model}"));
            if self.1.hold_switch.load(Ordering::SeqCst) {
                let _ended = PreparationEnded(&self.1.preparation_ended);
                self.1.switching.notify_one();
                self.1.resume_switch.notified().await;
            }
            if self.1.switch_failed.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            self.1.record("stop");
            *self.1.stopped_provider.lock().unwrap() = Some(self.0);
            self.1.stopped.notify_one();
            if self.1.hold_stop.load(Ordering::SeqCst) {
                self.1.resume_stop.notified().await;
            }
            if self.1.stop_failed.load(Ordering::SeqCst) {
                return Err(SECRET.into());
            }
            if self.1.already_gone.load(Ordering::SeqCst) {
                self.1.record("already gone");
                return Ok(StopOutcome::AlreadyGone);
            }
            Ok(StopOutcome::Stopped)
        })
    }
}

struct Rig {
    fake: Arc<Fake>,
    hosts: Arc<ChatHosts>,
    runtime: ChatRuntime,
    connection: WsConnection,
    output: Arc<Output>,
}

pub(crate) fn preparation_test_host() -> Arc<dyn TurnHost> {
    Rig::new().hosts
}

impl Rig {
    fn new() -> Self {
        let fake = Arc::new(Fake::default());
        let providers = crate::ws_turn::PROVIDERS
            .into_iter()
            .map(|name| {
                (
                    name,
                    Arc::new(Provider(name, fake.clone())) as Arc<dyn ProviderHost>,
                )
            })
            .collect();
        let hosts = Arc::new(ChatHosts::with_providers(fake.clone(), providers));
        Self::with_hosts(fake, hosts)
    }

    fn with_hosts(fake: Arc<Fake>, hosts: Arc<ChatHosts>) -> Self {
        let runtime = ChatRuntime::with_config_host(fake.clone())
            .with_turn_host(hosts.clone())
            .with_decision_host(hosts.clone())
            .with_reconnect_host(hosts.clone());
        let output = Arc::new(Output::default());
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::BreakGlass,
            sender: output.clone(),
        };
        Self {
            fake,
            hosts,
            runtime,
            connection,
            output,
        }
    }

    async fn send(&self, kind: &'static str, id: &str) {
        let frame = json!({"type":kind,"conversation_id":ID,"request_id":id,"content":"hello","provider":"claude"});
        self.runtime
            .handle(&self.connection, kind, frame)
            .await
            .unwrap();
    }

    async fn start(&self) -> Callbacks {
        self.send("chat_message", TURN).await;
        tokio::time::timeout(WAIT, self.fake.started.notified())
            .await
            .expect("stream started");
        self.hosts
            .callbacks(&target())
            .expect("provider must serve the active chat")
    }

    fn frames(&self) -> Vec<Value> {
        std::mem::take(&mut *self.output.0.lock().unwrap())
    }

    async fn bind_peer(&self) -> Arc<Output> {
        let output = Arc::new(Output::default());
        let connection = WsConnection {
            id: WsConnectionId::new(2),
            caller: Caller::BreakGlass,
            sender: output.clone(),
        };
        self.runtime
            .handle(&connection, "heartbeat", json!({"conversation_id": ID}))
            .await
            .unwrap();
        assert_eq!(
            self.runtime.connection_conversation(connection.id),
            Some((ID.into(), PROJECT.into()))
        );
        output
    }

    async fn receive_frames(
        &self,
        frames: &mut Vec<Value>,
        until: impl Fn(&Value) -> bool,
    ) -> Result<(), tokio::time::error::Elapsed> {
        tokio::time::timeout(WAIT, async {
            loop {
                frames.extend(self.frames());
                if frames.iter().any(&until) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
    }

    async fn decide(&self, target: &TurnIdentity, decision: ChatDecision<'_>) -> DecisionOutcome {
        DecisionHost::resolve(
            &*self.hosts,
            &Caller::BreakGlass,
            DecisionRequest {
                connection_id: self.connection.id,
                project_id: &target.project_id,
                session_id: &target.session_id,
                conversation_id: Some(&target.conversation_id),
                decision,
            },
        )
        .await
        .unwrap()
    }

    async fn pending(&self) -> Option<ReconnectSnapshot> {
        self.hosts.pending(&target()).await
    }
}

#[tokio::test]
async fn routes_by_name_without_fallback() {
    for name in crate::ws_turn::PROVIDERS {
        let rig = Rig::new();
        let session = rig
            .hosts
            .prepare(&request(name))
            .await
            .expect("configured provider must start");
        assert_eq!(session.config.provider.as_deref(), Some(name));
        assert_eq!(
            rig.fake.calls(),
            ["read".to_owned(), format!("start {name}")]
        );
    }
}

#[tokio::test]
async fn concurrent_prepares_cannot_start_competing_providers_for_one_identity() {
    let rig = Rig::new();
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let first = request("claude");
    let second = request("codex");
    let mut starting = rig.hosts.prepare(&first);
    tokio::select! {
        _ = &mut starting => panic!("first provider returned before release"),
        result = tokio::time::timeout(WAIT, rig.fake.starting.notified()) => result.unwrap(),
    }
    let mut competing = rig.hosts.prepare(&second);
    let mut refused = false;
    for _ in 0..20 {
        tokio::select! {
            biased;
            result = &mut competing => {
                assert!(result.is_err());
                refused = true;
                break;
            }
            () = tokio::task::yield_now() => {}
        }
    }
    assert!(!rig.fake.calls().iter().any(|call| call == "start codex"));
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.fake.resume_start.notify_one();
    let session = tokio::time::timeout(WAIT, starting).await.unwrap().unwrap();
    assert_eq!(session.config.provider.as_deref(), Some("claude"));
    if !refused {
        assert!(
            tokio::time::timeout(WAIT, competing)
                .await
                .unwrap()
                .is_err()
        );
    }
    assert!(!rig.fake.calls().iter().any(|call| call == "start codex"));
    let bound = rig.hosts.session(&target()).unwrap();
    assert!(Arc::ptr_eq(&bound.provider, &rig.hosts.providers["claude"]));
    let calls = rig.fake.calls();
    let starts: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("start "))
        .map(String::as_str)
        .collect();
    assert_eq!(starts, ["start claude"]);
}

#[tokio::test]
async fn concurrent_prepares_for_one_provider_share_the_started_session() {
    let rig = Rig::new();
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let mut first = request("claude");
    first.message_id = Some("message-one".into());
    let mut second = request("claude");
    second.request_id = "second".into();
    second.message_id = Some("message-two".into());
    let mut starting = rig.hosts.prepare(&first);
    tokio::select! {
        _ = &mut starting => panic!("first provider returned before release"),
        result = tokio::time::timeout(WAIT, rig.fake.starting.notified()) => result.unwrap(),
    }
    let mut attaching = rig.hosts.prepare(&second);
    for _ in 0..20 {
        tokio::select! {
            biased;
            _ = &mut attaching => panic!("second prepare returned before the first start"),
            () = tokio::task::yield_now() => {}
        }
    }
    assert_eq!(
        rig.fake
            .calls()
            .iter()
            .filter(|call| *call == "start claude")
            .count(),
        1
    );
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.fake.resume_start.notify_one();
    let first = tokio::time::timeout(WAIT, starting).await.unwrap().unwrap();
    let second = tokio::time::timeout(WAIT, attaching)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.session_ref, second.session_ref);
    assert_eq!(first.message_id, "message-one");
    assert_eq!(second.message_id, "message-two");
    assert_eq!(second.config.provider.as_deref(), Some("claude"));
    assert_eq!(
        rig.fake
            .calls()
            .iter()
            .filter(|call| *call == "start claude")
            .count(),
        1
    );
}

#[tokio::test]
async fn dropped_prepare_stops_the_partial_start_and_frees_the_identity() {
    let rig = Rig::new();
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let first = request("claude");
    let mut starting = rig.hosts.prepare(&first);
    tokio::select! {
        _ = &mut starting => panic!("first provider returned before release"),
        result = tokio::time::timeout(WAIT, rig.fake.starting.notified()) => result.unwrap(),
    }
    drop(starting);
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    tokio::time::timeout(WAIT, rig.fake.stopped.notified())
        .await
        .expect("dropped start must stop its provider");
    assert!(rig.hosts.callbacks(&target()).is_none());
    let next = request("codex");
    let session = tokio::time::timeout(WAIT, rig.hosts.prepare(&next))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.config.provider.as_deref(), Some("codex"));
    assert!(
        rig.fake
            .calls()
            .ends_with(&["stop".into(), "read".into(), "start codex".into()])
    );
}

#[tokio::test]
async fn wrong_provider_report_is_stopped_before_prepare_returns_an_error() {
    let rig = Rig::new();
    rig.fake.wrong_provider.store(true, Ordering::SeqCst);
    assert!(rig.hosts.prepare(&request("claude")).await.is_err());
    assert!(
        rig.fake
            .calls()
            .ends_with(&["start claude".into(), "stop".into()])
    );
    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
    assert!(rig.hosts.callbacks(&target()).is_none());
}

#[tokio::test]
async fn missing_and_unknown_provider_refuse_without_starting_another() {
    let fake = Arc::new(Fake::default());
    let hosts = ChatHosts::with_providers(
        fake.clone(),
        HashMap::from([(
            "claude",
            Arc::new(Provider("claude", fake.clone())) as Arc<dyn ProviderHost>,
        )]),
    );
    for name in ["codex", "unknown"] {
        assert!(hosts.prepare(&request(name)).await.is_err());
        assert!(!fake.calls().iter().any(|call| call.starts_with("start")));
    }
}

#[tokio::test]
async fn incomplete_providers_refuse_without_disclosing_the_request() {
    struct RefusingProvider;
    impl ProviderHost for RefusingProvider {}

    let provider: Arc<dyn ProviderHost> = Arc::new(RefusingProvider);
    let providers = crate::ws_turn::PROVIDERS
        .into_iter()
        .map(|name| (name, Arc::clone(&provider)))
        .collect();
    let hosts = ChatHosts::with_providers(Arc::new(Fake::default()), providers);
    for name in crate::ws_turn::PROVIDERS {
        let request = request(name);
        let Err(error) = hosts.prepare(&request).await else {
            panic!("provider must refuse")
        };
        assert!(!error.contains(SECRET));
    }
}

#[tokio::test]
async fn callbacks_and_debug_text_cannot_expose_tool_or_plan_payloads() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let hooks = callbacks.hooks(TURN).unwrap();
    let input = ToolCall {
        name: "Write".into(),
        input: json!({"file_path":"/private/fixture","content":SECRET}),
        tool_use_id: Some("a".into()),
    };
    let outcome = crate::hosts::interactions::PlanOutcome::Changes(Some(SECRET.into()));
    let text = format!("{hooks:?} {input:?} {outcome:?}");
    assert!(!text.contains(SECRET));
    assert!(!text.contains("/private/fixture"));
    rig.fake.stream_failed.store(true, Ordering::SeqCst);
    rig.fake.finish.notify_one();
    tokio::time::timeout(WAIT, async {
        while callbacks.hooks(TURN).is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!format!("{:?}", rig.frames()).contains(SECRET));
}

#[tokio::test]
async fn wrong_row_never_loads_its_keys() {
    for row in [
        TurnIdentity {
            session_id: "foreign".into(),
            ..target()
        },
        TurnIdentity {
            project_id: "foreign".into(),
            ..target()
        },
    ] {
        let rig = Rig::new();
        *rig.fake.row.lock().unwrap() = Some(row);
        assert!(rig.hosts.prepare(&request("claude")).await.is_err());
        assert!(rig.hosts.tool_policy(&target()).approved_tools.is_empty());
        assert!(
            !rig.fake
                .calls()
                .iter()
                .any(|call| call.starts_with("start"))
        );
    }
}

#[tokio::test]
async fn stored_chat_resolves_and_prepares_after_restart() {
    let rig = Rig::new();
    assert_eq!(
        TurnHost::resolve(&*rig.hosts, ID, Some(SESSION))
            .await
            .unwrap(),
        Some(target())
    );
    assert!(
        TurnHost::resolve(&*rig.hosts, "unknown", None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        TurnHost::resolve(&*rig.hosts, ID, Some("wrong"))
            .await
            .unwrap()
            .is_none()
    );
    rig.hosts.prepare(&request("claude")).await.unwrap();
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
}

#[tokio::test]
async fn read_failure_refuses_without_disclosing_details_or_calling_other_methods() {
    let rig = Rig::new();
    rig.fake.read_failed.store(true, Ordering::SeqCst);
    for kind in ["chat_message", "clear_chat", "delete_chat"] {
        rig.send(kind, TURN).await;
        let frames = rig.frames();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "error");
        assert_eq!(frames[0]["message"], "Chat target is unavailable");
    }
    rig.runtime
        .run_caller_turn(
            &Caller::BreakGlass,
            CallerTurn {
                conversation_id: ID.into(),
                request_id: TURN.into(),
                content: "hello".into(),
                ..Default::default()
            },
            rig.output.clone(),
        )
        .await
        .unwrap();
    assert_eq!(rig.frames()[0]["message"], "Chat target is unavailable");
    assert_eq!(rig.fake.calls(), ["read", "read", "read", "read"]);
}

#[tokio::test]
async fn model_change_reaches_provider_before_context_route() {
    let rig = Rig::new();
    rig.hosts
        .prepare(&request("claude"))
        .await
        .expect("initial model");
    rig.fake.switch_failed.store(true, Ordering::SeqCst);
    assert!(rig.hosts.switch_model(&target(), "new").await.is_err());
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("route new"))
    );
    rig.fake.switch_failed.store(false, Ordering::SeqCst);
    rig.hosts.switch_model(&target(), "new").await.unwrap();
    assert!(
        rig.fake
            .calls()
            .ends_with(&["switch new".into(), "route new".into()])
    );
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("new"));
}

#[tokio::test]
async fn activation_precedes_the_first_prompt_even_after_live_expiry() {
    let rig = Rig::new();
    rig.fake.ended.store(true, Ordering::SeqCst);
    let callbacks = rig.start().await;
    assert!(
        rig.fake
            .calls()
            .ends_with(&["activate".into(), "read".into(), "stream first".into()])
    );
    interactions::approve_always(&rig, &callbacks)
        .await
        .unwrap();
    rig.fake.ended.store(true, Ordering::SeqCst);
    rig.send("chat_message", "again").await;
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .unwrap();
    assert!(
        rig.fake
            .calls()
            .ends_with(&["activate".into(), "read".into(), "stream again".into()])
    );
}

#[tokio::test]
async fn failed_activation_never_sends_a_prompt() {
    let rig = Rig::new();
    rig.fake.ended.store(true, Ordering::SeqCst);
    rig.fake.activation_failed.store(true, Ordering::SeqCst);
    rig.send("chat_message", TURN).await;
    tokio::time::timeout(WAIT, async {
        while !rig.output.0.lock().unwrap().iter().any(|frame| {
            frame["type"] == "chat_error"
                && frame["code"] == "INTERNAL_ERROR"
                && frame["error"] == "Failed to start chat session. Please try again."
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("activation must refuse the turn");
    let calls = rig.fake.calls();
    assert!(calls.ends_with(&["activate".into(), "stop".into()]));
    let stops = calls.iter().filter(|call| call.as_str() == "stop").count();
    assert_eq!(stops, 1);
    assert!(!calls.iter().any(|call| call.starts_with("stream ")));
    assert!(rig.hosts.session(&target()).is_none());
    assert!(!format!("{:?}", rig.frames()).contains(SECRET));
}
