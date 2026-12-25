use std::sync::{Arc, Mutex};

use gobby_chat::ws_config::{
    AttachedConfig, ChatMode, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, LiveConfig,
    ManagedTerminal, PersonaDelivery, WorktreeSelector,
};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const CONVERSATION: &str = "chat-ws-idle";

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/chat_ws_",
            $name,
            ".json"
        ))
    };
}

#[derive(Default)]
struct Output(Mutex<Vec<Value>>);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("expected a text reply");
        };
        let value = serde_json::from_str(&text).expect("JSON WebSocket reply");
        self.0.lock().expect("reply log").push(value);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("configuration must not close the WebSocket");
    }
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("recorded configuration message has an exact claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("configuration dispatch completed");
}

struct Replay {
    runtime: ChatRuntime,
    replies: Vec<Value>,
    expected: Vec<Value>,
}

async fn replay(recording: &str) -> Replay {
    let recording: Value = serde_json::from_str(recording).expect("recorded fixture JSON");
    let runtime = ChatRuntime::with_config_host(Arc::new(Host::default()));
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: output.clone(),
    };
    for frame in recording["invocation"]["frames"]
        .as_array()
        .expect("recorded request frames")
    {
        let encoded = frame.as_str().expect("encoded request");
        dispatch(
            &runtime,
            &connection,
            serde_json::from_str(encoded).expect("recorded request JSON"),
        )
        .await;
    }
    let expected: Vec<Value> = recording["response"]
        .as_array()
        .expect("recorded response frames")
        .iter()
        .skip(1) // The daemon, not a chat claim, sends connection_established.
        .map(|frame| {
            serde_json::from_str(frame.as_str().expect("encoded reply"))
                .expect("recorded reply JSON")
        })
        .collect();
    let replies = std::mem::take(&mut *output.0.lock().expect("reply log"));
    Replay {
        runtime,
        replies,
        expected,
    }
}

#[tokio::test]
async fn recorded_set_agent() {
    let result = replay(fixture!("set_agent")).await;
    assert_eq!(result.replies, result.expected, "recorded agent change");
}

#[tokio::test]
async fn recorded_set_mode() {
    let result = replay(fixture!("set_mode")).await;
    assert_eq!(result.replies, result.expected, "recorded mode reply");
    let mode = result
        .runtime
        .pending_configuration(CONVERSATION)
        .and_then(|pending| pending.mode);
    assert_eq!(mode.as_deref(), Some("plan"), "recorded mode is pending");
}

#[tokio::test]
async fn recorded_set_project() {
    let result = replay(fixture!("set_project")).await;
    assert_eq!(result.replies, result.expected, "recorded project switch");
}

#[tokio::test]
async fn recorded_set_provider() {
    let result = replay(fixture!("set_provider")).await;
    assert_eq!(result.replies, result.expected, "recorded provider switch");
}

#[tokio::test]
async fn recorded_set_worktree() {
    let result = replay(fixture!("set_worktree")).await;
    assert_eq!(result.replies, result.expected, "recorded worktree switch");
}

#[derive(Default)]
struct Host {
    effects: Mutex<Vec<String>>,
    attached: Mutex<Option<AttachedConfig>>,
    delivery: Mutex<Option<PersonaDelivery>>,
    fail_mode_variables_once: Mutex<bool>,
    attached_reads: Mutex<Vec<(Option<String>, String)>>,
}

impl Host {
    fn take_effects(&self) -> Vec<String> {
        std::mem::take(&mut *self.effects.lock().expect("effect log"))
    }

    fn record(&self, effect: String) {
        self.effects.lock().expect("effect log").push(effect);
    }
}

impl ConfigHost for Host {
    fn attached<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async move {
            let project = match caller {
                Caller::BrowserConfined(scope) => Some(scope.project_id.clone()),
                _ => None,
            };
            self.attached_reads
                .lock()
                .expect("lookup log")
                .push((project, session_id.into()));
            // Allow an overbroad result so the runtime's returned-project check is exercised.
            Ok(self.attached.lock().expect("attached fixture").clone())
        })
    }

    fn worktree<'a>(
        &'a self,
        caller: &'a Caller,
        project_id: Option<&'a str>,
        selector: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        Box::pin(async move {
            match selector {
                WorktreeSelector::Path("/") => Ok(ConfigWorktree {
                    path: "/".into(),
                    branch: None,
                }),
                WorktreeSelector::Id("fixture-worktree") => Ok(ConfigWorktree {
                    path: "/fixture/worktree".into(),
                    branch: Some("fixture-branch".into()),
                }),
                WorktreeSelector::Id("foreign-worktree") => {
                    assert!(matches!(
                        caller,
                        Caller::BrowserConfined(scope) if scope.project_id == "live-project"
                    ));
                    assert_eq!(project_id, Some("live-project"));
                    Err(ConfigError {
                        code: "ERROR",
                        message: "Worktree unavailable".into(),
                    })
                }
                _ => Err(ConfigError {
                    code: "ERROR",
                    message: "Worktree unavailable".into(),
                }),
            }
        })
    }

    fn validate_agent<'a>(
        &'a self,
        _caller: &'a Caller,
        project: Option<&'a str>,
        provider: Option<&'a str>,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            self.record(format!("validate:{project:?}:{provider:?}:{name}"));
            Ok(())
        })
    }

    fn apply<'a>(
        &'a self,
        _caller: &'a Caller,
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            let event = match effect {
                ConfigEffect::CancelTurn { conversation_id } => format!("cancel:{conversation_id}"),
                ConfigEffect::PersistIdle { session_id, update } => {
                    format!("idle:{session_id}:{update:?}")
                }
                ConfigEffect::StopConversation { conversation_id } => {
                    format!("stop:{conversation_id}")
                }
                ConfigEffect::SyncLiveMode {
                    conversation_id,
                    mode,
                } => {
                    format!("sync:{conversation_id}:{}", mode.as_str())
                }
                ConfigEffect::ReleasePlanAsRequestChanges { conversation_id } => {
                    format!("request_changes:{conversation_id}")
                }
                ConfigEffect::PersistModeVariables { session_id, mode } => {
                    format!("vars:{session_id}:{}:{}", mode.as_str(), mode.level())
                }
                ConfigEffect::PersistAttachedMode { session_id, mode } => {
                    format!("attached:{session_id}:{}:{}", mode.as_str(), mode.level())
                }
            };
            self.record(event);
            if matches!(effect, ConfigEffect::PersistModeVariables { .. })
                && std::mem::take(
                    &mut *self
                        .fail_mode_variables_once
                        .lock()
                        .expect("failure fixture"),
                )
            {
                return Err(ConfigError {
                    code: "ERROR",
                    message: "Mode variable write failed".into(),
                });
            }
            Ok(())
        })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _caller: &'a Caller,
        session_id: &'a str,
        terminal_id: &'a str,
        name: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        Box::pin(async move {
            self.record(format!("persona:{session_id}:{terminal_id}:{name}"));
            self.delivery
                .lock()
                .expect("delivery fixture")
                .unwrap_or(PersonaDelivery::Failed)
        })
    }
}

fn connect(caller: Caller) -> (WsConnection, Arc<Output>) {
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller,
        sender: output.clone(),
    };
    (connection, output)
}

fn live_runtime(host: Arc<Host>, config: LiveConfig) -> ChatRuntime {
    let runtime = ChatRuntime::with_config_host(host);
    runtime.register_configured_conversation(
        CONVERSATION.into(),
        LiveConversation {
            session_id: "live-session".into(),
            project_id: "live-project".into(),
            last_activity: chrono::Utc::now(),
        },
        config,
    );
    runtime
}

fn replies(output: &Output) -> Vec<Value> {
    std::mem::take(&mut *output.0.lock().expect("reply log"))
}

#[tokio::test]
async fn recorded_set_agent_missing_name() {
    let result = replay(fixture!("set_agent_missing_name")).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing agent error"
    );
    assert_eq!(result.runtime.pending_configuration(CONVERSATION), None);
}

#[tokio::test]
async fn recorded_set_mode_invalid() {
    let result = replay(fixture!("set_mode_invalid")).await;
    let message = result.replies[0]["message"]
        .as_str()
        .expect("mode error message");
    assert!(message.starts_with("Invalid mode: synthetic-mode. Must be one of "));
    for name in ["normal", "accept_edits", "bypass", "plan"] {
        assert!(
            message.contains(&format!("'{name}'")),
            "mode error lists {name}"
        );
    }
    let mut actual = result.replies;
    // The recorder aliases Python's unordered set representation.
    actual[0]["message"] = result.expected[0]["message"].clone();
    assert_eq!(actual, result.expected, "recorded invalid mode envelope");
    assert_eq!(result.runtime.pending_configuration(CONVERSATION), None);
}

#[tokio::test]
async fn recorded_set_project_missing() {
    let result = replay(fixture!("set_project_missing")).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing project error"
    );
    assert_eq!(result.runtime.pending_configuration(CONVERSATION), None);
}

#[tokio::test]
async fn recorded_set_provider_invalid() {
    let result = replay(fixture!("set_provider_invalid")).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded invalid provider error"
    );
    assert_eq!(result.runtime.pending_configuration(CONVERSATION), None);
}

#[tokio::test]
async fn recorded_set_worktree_missing_path() {
    let result = replay(fixture!("set_worktree_missing_path")).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing worktree error"
    );
    assert_eq!(result.runtime.pending_configuration(CONVERSATION), None);
}

#[tokio::test]
async fn each_live_switch_cancels_stops_and_persists_before_staging_the_choice() {
    let cases = [
        (
            json!({"type":"set_agent","agent_name":"fixture-agent"}),
            "agent_changed",
            "Status",
            "agent_name",
            "fixture-agent",
        ),
        (
            json!({"type":"set_project","project_id":"next-project"}),
            "project_switched",
            "Project { project_id: \"next-project\", workspace_generation: 8 }",
            "project_id",
            "next-project",
        ),
        (
            json!({"type":"set_provider","provider":"codex"}),
            "provider_switched",
            "Provider(\"codex\")",
            "provider",
            "codex",
        ),
        (
            json!({"type":"set_worktree","worktree_id":"fixture-worktree"}),
            "worktree_switched",
            "Worktree { path: \"/fixture/worktree\", workspace_generation: 8 }",
            "worktree_path",
            "/fixture/worktree",
        ),
    ];
    for (mut frame, response, idle, field, choice) in cases {
        let host = Arc::new(Host::default());
        let runtime = live_runtime(
            host.clone(),
            LiveConfig {
                provider: Some("claude".into()),
                workspace_generation: 7,
                ..LiveConfig::default()
            },
        );
        let (connection, output) = connect(Caller::BreakGlass);
        frame["conversation_id"] = json!(CONVERSATION);
        dispatch(&runtime, &connection, frame).await;

        let mut expected = vec![
            format!("cancel:{CONVERSATION}"),
            format!("stop:{CONVERSATION}"),
            format!("idle:live-session:{idle}"),
        ];
        if field == "agent_name" {
            expected.insert(
                0,
                "validate:Some(\"live-project\"):Some(\"claude\"):fixture-agent".into(),
            );
        }
        assert_eq!(host.take_effects(), expected, "{field} effects");
        assert_eq!(
            runtime.conversation(CONVERSATION),
            None,
            "{field} removes live session"
        );
        let pending = runtime
            .pending_configuration(CONVERSATION)
            .expect("staged change");
        let actual = match field {
            "agent_name" => pending.agent_name,
            "project_id" => pending.project_id,
            "provider" => pending.provider,
            "worktree_path" => pending.worktree_path,
            _ => unreachable!("unknown fixture field"),
        };
        assert_eq!(actual.as_deref(), Some(choice), "{field} staged value");
        let frames = replies(&output);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], response);
        assert_eq!(frames[0]["conversation_id"], CONVERSATION);
    }
}

#[tokio::test]
async fn live_mode_sync_releases_a_blocked_plan_and_persists_normalized_variables() {
    let host = Arc::new(Host::default());
    let runtime = live_runtime(
        host.clone(),
        LiveConfig {
            mode: ChatMode::Plan,
            plan_waiting: true,
            ..LiveConfig::default()
        },
    );
    let (connection, output) = connect(Caller::BreakGlass);
    let frame = json!({"type":"set_mode","conversation_id":CONVERSATION,"mode":"accept_edits"});
    *host
        .fail_mode_variables_once
        .lock()
        .expect("failure fixture") = true;
    dispatch(&runtime, &connection, frame.clone()).await;
    assert_eq!(
        replies(&output),
        [json!({
            "type":"error","code":"ERROR","message":"Mode variable write failed",
        })]
    );
    assert_eq!(
        host.take_effects(),
        [
            format!("sync:{CONVERSATION}:normal"),
            format!("request_changes:{CONVERSATION}"),
            "vars:live-session:normal:1".into(),
        ]
    );
    assert_eq!(
        runtime
            .live_configuration(CONVERSATION)
            .expect("live configuration")
            .mode,
        ChatMode::Plan,
    );
    dispatch(
        &runtime,
        &connection,
        json!({"type":"set_mode","conversation_id":CONVERSATION,"mode":"plan"}),
    )
    .await;
    assert_eq!(
        host.take_effects(),
        [
            format!("sync:{CONVERSATION}:plan"),
            "vars:live-session:plan:0".into()
        ]
    );
    dispatch(&runtime, &connection, frame.clone()).await;
    dispatch(&runtime, &connection, frame).await;
    assert_eq!(
        host.take_effects(),
        [
            format!("sync:{CONVERSATION}:normal"),
            format!("request_changes:{CONVERSATION}"),
            "vars:live-session:normal:1".into(),
        ]
    );
    let config = runtime
        .live_configuration(CONVERSATION)
        .expect("live configuration");
    assert_eq!(config.mode, ChatMode::Normal);
    assert!(replies(&output).is_empty());
}

#[tokio::test]
async fn attached_mode_persists_and_agent_acknowledgement_requires_delivery() {
    let host = Arc::new(Host::default());
    *host.attached.lock().expect("attached fixture") = Some(AttachedConfig {
        project_id: "terminal-project".into(),
        provider: Some("codex".into()),
        mode: Some(ChatMode::Normal),
        terminal: Some(ManagedTerminal::Native("native-terminal".into())),
    });
    let runtime = ChatRuntime::with_config_host(host.clone());
    let (connection, output) = connect(Caller::BreakGlass);
    dispatch(
        &runtime,
        &connection,
        json!({
            "type":"set_mode","target_session_id":"terminal-session",
            "conversation_id":CONVERSATION,"mode":"plan",
        }),
    )
    .await;
    assert_eq!(host.take_effects(), ["attached:terminal-session:plan:0"]);
    assert_eq!(runtime.pending_configuration(CONVERSATION), None);
    assert!(replies(&output).is_empty());

    let frame = json!({"type":"set_agent","target_session_id":"terminal-session","agent_name":"fixture-agent"});
    *host.delivery.lock().expect("delivery fixture") = Some(PersonaDelivery::Unconfirmed);
    dispatch(&runtime, &connection, frame.clone()).await;
    assert_eq!(
        replies(&output),
        [json!({
            "type":"error","code":"PERSONA_DISPATCH_UNCONFIRMED","message":"Persona command delivery is unconfirmed",
        })]
    );

    *host.delivery.lock().expect("delivery fixture") = Some(PersonaDelivery::Delivered);
    dispatch(&runtime, &connection, frame).await;
    assert_eq!(
        host.take_effects(),
        [
            "validate:Some(\"terminal-project\"):Some(\"codex\"):fixture-agent",
            "persona:terminal-session:native-terminal:fixture-agent",
            "validate:Some(\"terminal-project\"):Some(\"codex\"):fixture-agent",
            "persona:terminal-session:native-terminal:fixture-agent",
        ]
    );
    assert_eq!(
        replies(&output),
        [json!({
            "type":"agent_changed","target_session_id":"terminal-session","agent_name":"fixture-agent",
        })]
    );
}

#[tokio::test]
async fn verified_scope_blocks_cross_session_and_cross_project_changes_before_effects() {
    let host = Arc::new(Host::default());
    *host.attached.lock().expect("attached fixture") = Some(AttachedConfig {
        project_id: "live-project".into(),
        provider: Some("codex".into()),
        mode: Some(ChatMode::Normal),
        terminal: Some(ManagedTerminal::Native("native-terminal".into())),
    });
    let runtime = live_runtime(host.clone(), LiveConfig::default());
    let (connection, output) = connect(Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: "live-project".into(),
        session_id: Some("live-session".into()),
        run_id: None,
        expires_at: i64::MAX,
    }));
    for frame in [
        json!({"type":"set_project","conversation_id":CONVERSATION,"project_id":"other-project"}),
        json!({"type":"set_mode","conversation_id":"unknown-conversation","mode":"plan"}),
        json!({"type":"set_agent","conversation_id":CONVERSATION,"target_session_id":"other-session","agent_name":"fixture-agent"}),
    ] {
        dispatch(&runtime, &connection, frame).await;
    }

    assert!(host.take_effects().is_empty());
    assert_eq!(
        runtime.live_configuration(CONVERSATION),
        Some(LiveConfig::default())
    );
    assert_eq!(runtime.pending_configuration(CONVERSATION), None);
    assert_eq!(runtime.pending_configuration("unknown-conversation"), None);
    assert_eq!(runtime.connection_conversation(connection.id), None);
    let frames = replies(&output);
    assert_eq!(frames.len(), 3);
    assert!(frames.iter().all(|frame| frame["code"] == "FORBIDDEN"));
    let (internal, internal_output) = connect(Caller::Internal {
        family: "fixture",
        on_behalf: None,
    });
    let attached = json!({"type":"set_mode","target_session_id":"other-session","mode":"plan"});
    dispatch(&runtime, &internal, attached.clone()).await;
    assert_eq!(replies(&internal_output)[0]["code"], "FORBIDDEN");
    assert!(host.attached_reads.lock().expect("lookup log").is_empty());

    let (project_only, project_output) = connect(Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: "other-project".into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }));
    dispatch(&runtime, &project_only, attached.clone()).await;
    let foreign = replies(&project_output);
    *host.attached.lock().expect("attached fixture") = None;
    dispatch(&runtime, &project_only, attached).await;
    assert_eq!(
        foreign,
        [json!({
            "type":"error","code":"NOT_FOUND","message":"Session not found: other-session",
        })]
    );
    assert_eq!(
        replies(&project_output),
        foreign,
        "foreign and absent replies match"
    );
    assert_eq!(
        *host.attached_reads.lock().expect("lookup log"),
        vec![(Some("other-project".into()), "other-session".into()); 2],
    );

    dispatch(
        &runtime,
        &connection,
        json!({
            "type":"set_worktree","conversation_id":CONVERSATION,"worktree_id":"foreign-worktree",
        }),
    )
    .await;
    assert_eq!(
        replies(&output),
        [json!({
            "type":"error","code":"ERROR","message":"Worktree unavailable",
        })]
    );
    assert!(host.take_effects().is_empty());
    assert_eq!(runtime.pending_configuration(CONVERSATION), None);
}
