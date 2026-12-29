use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::acp::SandboxPrepare;
use gobby_core::admission::Caller;
use gobby_core::child::fake::Record;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;

use super::super::Host;
use super::mode::ModeConfig;
use super::observation::Observation;
use crate::caller_turn::{CallerTurn, CallerTurnEnd};
use crate::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy, SandboxSnapshot};
use crate::hosts::ports::{HostPorts, StoredChat};
use crate::hosts::{ChatHosts, ProviderHost};
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_decisions::{ChatDecision, DecisionHost, DecisionOutcome, DecisionRequest};
use crate::ws_heartbeat::ChatRuntime;
use crate::ws_turn::{TurnEnd, TurnHost, TurnIdentity, TurnRequest, TurnSession};

const CONVERSATION: &str = "droid-fixture";
const SESSION: &str = "22222222-0000-4000-8000-000000000002";
const PROJECT: &str = "33333333-0000-4000-8000-000000000002";
const SESSION_REF: &str = "fixture#2";
const PERSONA: &str = "private fixture persona";
const WAIT: Duration = Duration::from_secs(30);

pub(super) struct Fixture {
    runtime: ChatRuntime,
    hosts: Arc<ChatHosts>,
    provider: Arc<Host>,
    ports: Arc<Ports>,
    output: Arc<Output>,
    observation: Arc<Observation>,
    mode_config: Arc<ModeConfig>,
    dir: TempDir,
}

impl Fixture {
    pub(super) fn new(script: &str, mode: ChatMode) -> Self {
        Self::with_sandbox(script, mode, None, None)
    }

    pub(super) fn with_sandbox(
        script: &str,
        mode: ChatMode,
        policy: Option<Value>,
        prepare: Option<SandboxPrepare>,
    ) -> Self {
        Self::with_watchdog(script, mode, policy, prepare, None)
    }

    pub(super) fn with_watchdog(
        script: &str,
        mode: ChatMode,
        policy: Option<Value>,
        prepare: Option<SandboxPrepare>,
        watchdog: Option<PathBuf>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("isolated provider directory");
        let cwd = dir.path().canonicalize().expect("fixture cwd is canonical");
        let driver = std::env::var_os("GOBBY_TEST_FAKE_CHILD").expect("fake-child harness binary");
        let program = cwd.join(Path::new(&driver).file_name().unwrap());
        std::fs::copy(driver, &program).expect("copy fixture executable");
        std::fs::write(dir.path().join(".fake-child-script"), script)
            .expect("write fixture script");

        let ports = Arc::new(Ports {
            cwd,
            mode,
            reject_launch: AtomicBool::new(false),
            sandbox_policy: policy,
        });
        let watchdog = watchdog.unwrap_or_else(|| program.clone());
        let provider = Arc::new(Host::fixture(program, watchdog, prepare));
        let hosts = Arc::new(ChatHosts::with_providers(
            ports.clone(),
            HashMap::from([("droid", provider.clone() as Arc<dyn ProviderHost>)]),
        ));
        let observation = Arc::new(Observation::default());
        let mode_config = Arc::new(ModeConfig::default());
        let runtime = ChatRuntime::with_config_host(mode_config.clone())
            .with_turn_host(hosts.clone())
            .with_decision_host(hosts.clone())
            .with_lifecycle(observation.clone());
        let output = Arc::new(Output {
            frames: Mutex::default(),
            observation: observation.clone(),
            refuse_answer: AtomicBool::new(false),
            changed: Notify::new(),
        });

        Self {
            runtime,
            hosts,
            provider,
            ports,
            output,
            observation,
            mode_config,
            dir,
        }
    }

    pub(super) fn reject_launch(&self, reject: bool) {
        self.ports.reject_launch.store(reject, Ordering::Relaxed);
    }

    pub(super) fn refuse_answer(&self) {
        self.output.refuse_answer.store(true, Ordering::Relaxed);
    }

    pub(super) fn record(&self, launch: usize) -> Option<Record> {
        Record::read(self.dir.path(), launch)
    }

    pub(super) fn workspace(&self) -> &Path {
        &self.ports.cwd
    }

    pub(super) fn set_script(&self, script: &str) {
        std::fs::write(self.dir.path().join(".fake-child-script"), script)
            .expect("replace fixture script before launch");
    }

    pub(super) fn expected_prompt(&self, prompt: &str, first: bool) -> String {
        let persona = if first {
            "private fixture persona\n\n"
        } else {
            ""
        };
        format!(
            "{persona}Gobby Session ID: {SESSION_REF}\nProject ID: {PROJECT}\n\
             Working directory: {}\nSource: droid\n\
             Use session_id in MCP tool calls (gobby-tasks, gobby-memory, etc.)\n\n{prompt}",
            self.ports.cwd.display()
        )
    }

    pub(super) fn expected_resume(&self) -> Value {
        json!({
            "jsonrpc":"2.0", "type":"request", "factoryApiVersion":"1.0.0",
            "factoryProtocolVersion":"1.25.0", "id":"gobby-init-1",
            "method":"droid.initialize_session", "params":{
                "machineId":"gobby-web-chat", "cwd":self.ports.cwd, "sessionId":"fixture-sdk-1",
                "modelId":"fixture-model"
            }
        })
    }

    pub(super) async fn switch_model(&self, model: &str) -> Result<(), String> {
        tokio::time::timeout(WAIT, self.hosts.switch_model(&target(), model))
            .await
            .expect("Droid model switch must finish")
    }

    pub(super) fn frames(&self) -> Vec<Value> {
        self.output.frames.lock().unwrap().clone()
    }

    pub(super) fn trace(&self) -> Vec<&'static str> {
        self.observation.trace()
    }

    pub(super) fn gates(&self) -> Vec<Value> {
        self.observation.gates()
    }

    pub(super) fn answer_before_tool(&self, response: Value) {
        let Value::Object(response) = response else {
            panic!("fixture before-tool response must be an object");
        };
        self.observation.answer_before_tool(response);
    }

    pub(super) fn stage_context(&self, text: &str) {
        self.observation.stage_context(text);
    }

    pub(super) async fn frame_of_type(&self, kind: &str) -> Value {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.output.changed.notified();
                if let Some(frame) = self
                    .frames()
                    .into_iter()
                    .find(|frame| frame["type"] == kind)
                {
                    return frame;
                }
                notified.await;
            }
        })
        .await
        .expect("fixture event must arrive")
    }

    pub(super) async fn decide(&self, decision: ChatDecision<'_>) -> DecisionOutcome {
        DecisionHost::resolve(
            self.hosts.as_ref(),
            &Caller::BreakGlass,
            DecisionRequest {
                connection_id: WsConnectionId::new(1),
                project_id: PROJECT,
                session_id: SESSION,
                conversation_id: Some(CONVERSATION),
                decision,
            },
        )
        .await
        .expect("fixture decision must be recognized")
    }

    pub(super) async fn prepare(&self, request_id: &str) -> Result<(TurnSession, bool), String> {
        Self::prepare_on(&self.hosts, request_id).await
    }

    pub(super) async fn prepare_default(
        &self,
        request_id: &str,
    ) -> Result<(TurnSession, bool), String> {
        let hosts = ChatHosts::new(self.ports.clone());
        Self::prepare_on(&hosts, request_id).await
    }

    async fn prepare_on(
        hosts: &ChatHosts,
        request_id: &str,
    ) -> Result<(TurnSession, bool), String> {
        let request = TurnRequest {
            target: target(),
            request_id: request_id.into(),
            message_id: Some(request_id.into()),
            provider: Some("droid".into()),
            model: None,
            content: String::new(),
            content_blocks: Vec::new(),
            pending: None,
            live_config: None,
            injected_context: None,
        };
        tokio::time::timeout(WAIT, hosts.prepare_with_host_status(&request))
            .await
            .expect("Droid prepare must finish")
    }

    pub(super) async fn turn(&self, request_id: &str, content: &str) -> CallerTurnEnd {
        let turn = CallerTurn {
            conversation_id: CONVERSATION.into(),
            request_id: request_id.into(),
            content: content.into(),
            provider: Some("droid".into()),
            model: None,
            project_id: Some(PROJECT.into()),
        };
        tokio::time::timeout(
            WAIT,
            self.runtime
                .run_caller_turn(&Caller::BreakGlass, turn, self.output.clone()),
        )
        .await
        .expect("fixture turn must end")
        .expect("fixture output is available")
    }

    pub(super) async fn stop(&self) {
        self.stop_attempt()
            .await
            .expect("fixture child must be reaped");
    }

    pub(super) async fn stop_attempt(&self) -> Result<(), String> {
        tokio::time::timeout(WAIT, self.hosts.end(&target(), TurnEnd::Reset))
            .await
            .expect("fixture child stop must finish")
    }

    #[cfg(unix)]
    pub(super) async fn close_connection(&self) {
        let session = self.provider.session(&target()).expect("Droid session");
        session
            .lock()
            .await
            .close()
            .await
            .expect("close old fixture connection");
    }

    #[cfg(unix)]
    pub(super) async fn settle_cancelled_turn(&self) {
        self.runtime
            .interrupt(&target())
            .await
            .expect("interrupt turn");
    }

    pub(super) fn fail_child_stops(&self, count: usize) {
        self.provider
            .connector
            .as_ref()
            .expect("Droid fixture connector")
            .stop_failures
            .store(count, Ordering::Relaxed);
    }

    #[cfg(unix)]
    pub(super) async fn child_id(&self) -> u32 {
        let session = self.provider.session(&target()).expect("Droid session");
        session
            .lock()
            .await
            .connection
            .as_ref()
            .and_then(super::super::Connection::child_id)
            .expect("Droid child ID")
    }

    pub(super) async fn owns_child(&self) -> bool {
        let Some(session) = self.provider.session(&target()) else {
            return false;
        };
        session.lock().await.connection.is_some()
    }

    pub(super) async fn interrupt(&self) {
        let connection = self.connection();
        let frame = json!({"conversation_id":CONVERSATION});
        tokio::time::timeout(
            WAIT,
            self.runtime.handle_turn(&connection, "stop_chat", &frame),
        )
        .await
        .expect("fixture interrupt must finish")
        .expect("fixture chat runtime handles stop")
        .expect("fixture chat sink must accept the stop response");
    }

    pub(super) async fn set_mode(&self, mode: ChatMode, refuse_persist: bool) {
        self.mode_config.refuse_persist(refuse_persist);
        let frame = json!({"conversation_id":CONVERSATION,"mode":mode.as_str()});
        self.runtime
            .handle_configuration(&self.connection(), "set_mode", &frame)
            .await
            .expect("fixture chat sink must accept the mode response");
    }

    pub(super) fn configured_mode(&self) -> Option<ChatMode> {
        self.runtime
            .state()
            .conversations
            .get(CONVERSATION)
            .map(|(_, config)| config.mode)
    }

    fn connection(&self) -> WsConnection {
        WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::BreakGlass,
            sender: self.output.clone(),
        }
    }
}

fn target() -> TurnIdentity {
    TurnIdentity {
        conversation_id: CONVERSATION.into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
    }
}

#[tokio::test]
async fn serving_stop_reaps_droid_during_a_blocked_prompt_write() {
    use gobby_core::process_identity::table::is_alive;
    use tokio::time::{Instant, timeout, timeout_at};

    let script = format!(
        "{}reply-json-rpc {}\nhang\n",
        super::START,
        super::initialized()
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    fixture.prepare("ready").await.expect("initialize Droid");
    let pid = fixture.child_id().await;
    assert!(is_alive(pid), "fixture owns a live Droid child");

    let prompt = "x".repeat(256 * 1024);
    let mut turn = std::pin::pin!(fixture.turn("blocked-write", &prompt));
    let blocked = async {
        while timeout(Duration::from_millis(50), fixture.owns_child())
            .await
            .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = &mut turn => panic!("Droid prompt completed while the fixture cannot read"),
        result = timeout(Duration::from_secs(12), blocked) => {
            result.expect("fixture holds the connection across the blocked write");
        }
    }

    let target = target();
    let cutoff = Instant::now() + Duration::from_secs(1);
    let (turn, (stopped, child_gone)) = tokio::join!(timeout(WAIT, turn), async {
        let stopped = timeout_at(cutoff, fixture.provider.stop_serving(&target, cutoff)).await;
        (stopped, !is_alive(pid))
    });
    turn.expect("fixture turn settles after its write stops");
    fixture.stop().await;
    assert!(!is_alive(pid), "fixture cleanup reaps the child");

    stopped
        .expect("serving stop finishes before the Droid cutoff")
        .expect("serving stop confirms Droid exit");
    assert!(child_gone, "Droid child survived serving stop");
}

struct Ports {
    cwd: PathBuf,
    mode: ChatMode,
    reject_launch: AtomicBool,
    sandbox_policy: Option<Value>,
}

impl HostPorts for Ports {
    fn read<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            Ok(
                (conversation == CONVERSATION && session_hint.is_none_or(|hint| hint == SESSION))
                    .then(|| StoredChat {
                        target: target(),
                        config: LiveConfig {
                            provider: Some("droid".into()),
                            mode: self.mode,
                            ..LiveConfig::default()
                        },
                        model: Some("fixture-model".into()),
                        project_root: Some(self.cwd.clone()),
                        approved_tools: Vec::new(),
                        ended: false,
                        cleared_external_id: None,
                    }),
            )
        })
    }

    fn launch<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnRequest,
        row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async move {
            if self.reject_launch.load(Ordering::Relaxed) {
                return Err("fixture launch unavailable".into());
            }
            Ok(ProviderLaunch {
                cwd: self.cwd.clone(),
                workspace_generation: row.config.workspace_generation,
                model: row.model.clone(),
                reasoning_effort: None,
                permission_mode: row.config.mode,
                sandbox: SandboxSnapshot {
                    policy_hash: "fixture-policy".into(),
                    policy: self
                        .sandbox_policy
                        .clone()
                        .map_or(SandboxPolicy::Disabled, SandboxPolicy::Enabled),
                },
                daemon_port: 1,
                websocket_port: 2,
                provider_resume_id: None,
                session_ref: Some(SESSION_REF.into()),
                source_session_id: None,
                history: LaunchHistory::None,
                system_prompt_override: Some(PERSONA.into()),
                agy_hook_proof: None,
            })
        })
    }

    fn activate<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn clear<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn persist_approval<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn global_rules(&self) -> Option<Value> {
        None
    }

    fn set_context_route<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn plan_timed_out<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct Output {
    frames: Mutex<Vec<Value>>,
    observation: Arc<Observation>,
    refuse_answer: AtomicBool,
    changed: Notify,
}

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        // Pending turn notifications enqueue synchronously and drop the receipt future.
        if let WsFrame::Text(text) = frame {
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["content"] == "fixture answer" && self.refuse_answer.load(Ordering::Relaxed) {
                return Box::pin(async { Err(WsSendRefused) });
            }
            self.observation.frame(&frame);
            self.frames.lock().unwrap().push(frame);
            self.changed.notify_one();
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}
