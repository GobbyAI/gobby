//! The chat behind the responder (#27280 pair D): one `web_chat` session for each comms session,
//! run through the chat runtime. Python: `ChatSessionCommsBackend` in
//! `src/gobby/communications/chat_backend.py`.

#[path = "chat_turn/lifetime.rs"]
mod lifetime;
#[path = "chat_turn/native_channels.rs"]
mod native_channels;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use gobby_chat::turn_output::{TurnOutput, TurnStreamError};
use gobby_chat::ws_config::{
    AttachedConfig, ChatMode, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, LiveConfig,
    PersonaDelivery, WorktreeSelector,
};
use gobby_chat::ws_decisions::{DecisionError, DecisionHost, DecisionOutcome, DecisionRequest};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_turn::{
    TurnChunk, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnRequest, TurnSession,
};
use gobby_comms::adapter::ChannelAdapter;
use gobby_comms::model::ChannelConfig;
use gobby_comms::responder::{CommunicationsResponder, ResponderBackend, ResponderContext};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::OperatorIoInputs;
use gobby_daemon::comms_activation::chat_sessions::{
    ChatSessionBackend, ChatSessionParts, NOT_RESET, TelegramReplySpeech, TelegramReplySpeechError,
};
use gobby_daemon::comms_activation::chat_transport::GROUP_ERROR;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, timeout};
use uuid::Uuid;

use super::approvals::chatting_with_inputs;
use super::chat_replies::{Comms, PROVIDER_FAILURES, Place, context};
use super::native_actions::{Loss, Native, eventually};
use super::questions::{PERSONAL, approval, message_of, session_after, stored_session};
use super::{WAIT, deliver_telegram_update, telegram_channel};

const MEMBER: i64 = 4999;
const GROUP: i64 = -1_004_200;
const TOPIC: i64 = 7;
const SLOW_STOP: Duration = Duration::from_secs(4);
const NO_AGENT: &str =
    "Configure responder.agent with an enabled agent definition before sending messages.";

/// One turn as the chat host ran it.
#[derive(Clone, Debug, PartialEq)]
struct Ran {
    session: String,
    project: String,
    provider: Option<String>,
    model: Option<String>,
    mode: &'static str,
    agent: Option<String>,
    content: String,
}

/// A chat host over the hub's rows: a conversation is the id of its `web_chat` session. A turn
/// whose content holds "wait" lasts until `finish`, and one with "fail" fails.
#[derive(Default)]
struct Host {
    refuses_mode_save: AtomicBool,
    pool: OnceLock<Arc<Pool>>,
    ran: Mutex<Vec<Ran>>,
    /// The session and mode of every stored mode.
    modes: Mutex<Vec<(String, &'static str)>>,
    ended: Mutex<Vec<String>>,
    /// The sessions whose waiting turn was dropped.
    stopped: Mutex<Vec<String>>,
    started: Notify,
    finish: Notify,
    refuses_end: AtomicBool,
    /// Whether a dropped waiting turn needs `SLOW_STOP` to end.
    stops_slowly: AtomicBool,
    /// How many running turns a later one interrupted.
    superseded: AtomicUsize,
    /// Whether anyone answered an approval, a plan or a question.
    decided: AtomicBool,
    /// Another session or project that every conversation is resolved to.
    elsewhere: Mutex<Option<(Option<Uuid>, Option<Uuid>)>>,
}

impl Host {
    fn ran(&self) -> Vec<Ran> {
        self.ran.lock().unwrap().clone()
    }

    fn ended(&self) -> Vec<String> {
        self.ended.lock().unwrap().clone()
    }

    async fn started(&self) -> Result<()> {
        let started = timeout(WAIT, self.started.notified()).await;
        started.context("the turn never ran")
    }
}

struct Waiting<'a>(&'a Host, &'a str);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.0.stops_slowly.load(Ordering::SeqCst) {
            std::thread::sleep(SLOW_STOP);
        }
        self.0.stopped.lock().unwrap().push(self.1.to_owned());
    }
}

impl TurnHost for Host {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            let Ok(id) = Uuid::parse_str(conversation) else {
                return Ok(None);
            };
            let pool = self.pool.get().expect("the host's hub");
            let client = pool.get().await.map_err(|error| error.to_string())?;
            let row = client
                .query_opt(
                    "SELECT project_id FROM sessions WHERE id = $1 AND session_type = 'web_chat'",
                    &[&id],
                )
                .await
                .map_err(|error| error.to_string())?;
            let (session, project) = self.elsewhere.lock().unwrap().unwrap_or_default();
            Ok(row.map(|row| TurnIdentity {
                conversation_id: conversation.into(),
                project_id: project.unwrap_or_else(|| row.get(0)).to_string(),
                session_id: session.unwrap_or(id).to_string(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let live = request.live_config.clone().unwrap_or_default();
            let pending = request.pending.clone().unwrap_or_default();
            let mode = match pending.mode.as_deref() {
                Some("normal") => ChatMode::Normal,
                Some("bypass") => ChatMode::Bypass,
                Some("plan") => ChatMode::Plan,
                _ => live.mode,
            };
            let agent = pending.agent_name.or(live.agent_name);
            let target = &request.target;
            self.ran.lock().unwrap().push(Ran {
                session: target.session_id.clone(),
                project: target.project_id.clone(),
                provider: request.provider.clone(),
                model: request.model.clone(),
                mode: mode.as_str(),
                agent: agent.clone(),
                content: request.content.clone(),
            });
            Ok(TurnSession {
                config: LiveConfig {
                    mode,
                    provider: request.provider.clone().or(live.provider),
                    agent_name: agent,
                    ..LiveConfig::default()
                },
                message_id: "fixture-message".into(),
                session_ref: "fixture#1".into(),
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
            if request.content.contains("wait") {
                let waiting = Waiting(self, &request.target.session_id);
                self.started.notify_one();
                self.finish.notified().await;
                std::mem::forget(waiting);
            }
            if request.content.contains("fail") {
                return Err(match request.content.as_str() {
                    "fail: rate limit" => TurnStreamError::RateLimited,
                    "fail: sign-in" => TurnStreamError::Auth,
                    "fail: timeout" => TurnStreamError::Timeout,
                    "fail: connection" => TurnStreamError::Connection,
                    _ => TurnStreamError::Internal,
                });
            }
            let answer = TurnChunk {
                content: format!("answer: {}", request.content),
                content_blocks: Vec::new(),
            };
            let sent = output.chunk(answer).await;
            sent.map_err(|_| TurnStreamError::OutputClosed)?;
            Ok(TurnCompletion {
                sdk_session_id: "fixture-sdk-session".into(),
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
            if self.refuses_end.load(Ordering::SeqCst) {
                return Err("synthetic refusal".into());
            }
            if matches!(reason, TurnEnd::Superseded) {
                self.superseded.fetch_add(1, Ordering::SeqCst);
            }
            self.ended.lock().unwrap().push(target.session_id.clone());
            Ok(())
        })
    }

    fn live_model(&self, target: &TurnIdentity) -> Option<String> {
        let ran = self.ran.lock().unwrap();
        let last = ran
            .iter()
            .rev()
            .find(|ran| ran.session == target.session_id);
        last.and_then(|ran| ran.model.clone())
    }
}

impl DecisionHost for Host {
    fn resolve<'a>(
        &'a self,
        _: &'a Caller,
        _: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        self.decided.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(DecisionOutcome::NotPending) })
    }
}

fn not_in_fixture() -> ConfigError {
    ConfigError {
        code: "FIXTURE",
        message: "the fixture only stores modes".into(),
    }
}

/// A turn stores its configured mode before the agent runs. Nothing else is configured here.
impl ConfigHost for Host {
    fn attached<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async { Err(not_in_fixture()) })
    }

    fn worktree<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        Box::pin(async { Err(not_in_fixture()) })
    }

    fn validate_agent<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: Option<&'a str>,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async { Err(not_in_fixture()) })
    }

    fn apply<'a>(
        &'a self,
        _: &'a Caller,
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            if matches!(effect, ConfigEffect::SyncLiveMode { .. }) {
                return Ok(());
            }
            let ConfigEffect::PersistModeVariables { session_id, mode } = effect else {
                return Err(not_in_fixture());
            };
            if self.refuses_mode_save.load(Ordering::SeqCst) {
                return Err(not_in_fixture());
            }
            let stored = (session_id.to_owned(), mode.as_str());
            self.modes.lock().unwrap().push(stored);
            Ok(())
        })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        Box::pin(async { PersonaDelivery::Failed })
    }
}

/// The backend over the hub, with a chat host and a chat in memory.
struct Chat {
    native: Native,
    host: Arc<Host>,
    comms: Arc<Comms>,
    backend: Arc<ChatSessionBackend>,
}

impl Chat {
    async fn new() -> Result<Self> {
        Self::with_candidates(json!([])).await
    }

    async fn with_candidates(candidates: Value) -> Result<Self> {
        Self::with_setting("chat.candidates", candidates).await
    }

    async fn with_setting(key: &str, value: Value) -> Result<Self> {
        let native = Native::new().await?;
        // Only a daemon with its lease stores a chat.
        native.lease(1).await?;
        let pool = native.rig.pool.clone();
        pool.get()
            .await?
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, '_personal') ON CONFLICT DO NOTHING",
                &[&PERSONAL],
            )
            .await?;
        let host = Arc::new(Host {
            pool: OnceLock::from(pool.clone()),
            ..Host::default()
        });
        let comms = Arc::new(Comms::default());
        let values = Map::from_iter([(key.into(), value)]);
        let (_, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(values),
        });
        let runtime = ChatRuntime::with_config_host(host.clone()).with_turn_host(host.clone());
        let backend = Arc::new(ChatSessionBackend::new(ChatSessionParts {
            runtime: Arc::new(runtime),
            comms: comms.clone(),
            pool,
            machine_id: native.rig.machine,
            config,
        }));
        Ok(Self {
            native,
            host,
            comms,
            backend,
        })
    }

    async fn says(&self, comms_session: Uuid, content: &str) -> Result<Option<String>> {
        let context = message(comms_session, content, &helper());
        Ok(self.backend.run_turn(context).await?)
    }

    /// Starts a turn that waits, and returns once the agent runs.
    async fn waiting(&self, comms_session: Uuid) -> Result<Turn> {
        let backend = self.backend.clone();
        let context = message(comms_session, "wait", &helper());
        let capture = self.native.rig.pool.capture_fence();
        let turn = capture.scope(async move { backend.run_turn(context).await.ok() });
        let turn = tokio::spawn(turn);
        self.host.started().await?;
        Ok(turn)
    }

    /// The stored chats as (id, project, source, model), oldest first.
    async fn chats(&self) -> Result<Vec<(String, Uuid, String, Option<String>)>> {
        let client = self.native.rig.pool.get().await?;
        let rows = client
            .query(
                "SELECT id::text, project_id, source, model FROM sessions \
                 WHERE session_type = 'web_chat' AND machine_id = $1 ORDER BY created_at",
                &[&self.native.rig.machine],
            )
            .await?;
        let chat = |row: &tokio_postgres::Row| (row.get(0), row.get(1), row.get(2), row.get(3));
        Ok(rows.iter().map(chat).collect())
    }
}

type Turn = JoinHandle<Option<Option<String>>>;

async fn ended(turn: Turn) -> Result<()> {
    let ended = timeout(WAIT, turn).await;
    ended.context("the turn goes on")??;
    Ok(())
}

fn helper() -> Value {
    json!({"agent": "helper"})
}

/// A private message of `comms_session` on a channel with the given responder settings.
fn message(comms_session: Uuid, content: &str, settings: &Value) -> ResponderContext {
    let mut context = context(Place::Private, content);
    context.message.session_id = Some(comms_session);
    context.responder_config = settings.as_object().cloned().unwrap_or_default();
    context
}

#[tokio::test]
async fn a_comms_sessions_messages_share_one_chat_with_its_settings() -> Result<()> {
    let chat = Chat::with_candidates(json!([{"candidate": "grok/unused"}])).await?;
    let project = chat.native.project;
    let settings = json!({
        "agent": " helper ", "provider": "codex", "model": "m-1", "chat_mode": "plan",
        "project_id": project.to_string(),
    });
    let sender = Uuid::new_v4();
    for content in ["one", "two"] {
        let reply = chat.backend.run_turn(message(sender, content, &settings));
        assert_eq!(reply.await?, None, "the transport sends the reply");
    }
    let chats = chat.chats().await?;
    assert_eq!(chats.len(), 1, "one stored chat");
    let (session, ..) = &chats[0];
    let row = (session.clone(), project, "codex".into(), Some("m-1".into()));
    assert_eq!(chats, [row]);
    let ran = |content: &str| Ran {
        session: session.clone(),
        project: project.to_string(),
        provider: Some("codex".into()),
        model: Some("m-1".into()),
        mode: "plan",
        agent: Some("helper".into()),
        content: content.into(),
    };
    assert_eq!(chat.host.ran(), [ran("one"), ran("two")]);
    let mut modes = chat.host.modes.lock().unwrap().clone();
    modes.dedup();
    assert_eq!(modes, [(session.clone(), "plan")], "the stored mode");
    assert_eq!(chat.comms.texts(), ["answer: one", "answer: two"]);
    assert_eq!(chat.host.ended(), [] as [String; 0]);

    // Another conversation has its own.
    let other = message(Uuid::new_v4(), "three", &settings);
    chat.backend.run_turn(other).await?;
    assert_eq!(chat.chats().await?.len(), 2);
    assert_ne!(&chat.host.ran()[2].session, session);
    Ok(())
}

/// An agent is the only setting a channel needs.
#[tokio::test]
async fn a_chat_defaults_to_the_first_usable_candidate_and_the_personal_project() -> Result<()> {
    let candidates = json!([
        {"candidate": "endpoint:lab/m-0"},
        {"candidate": "grok/m-2", "reasoning_effort": "high"},
        {"candidate": "codex/m-3"},
    ]);
    for (candidates, provider, model) in [
        (candidates, "grok", Some("m-2")),
        (json!([]), "claude", None),
    ] {
        let chat = Chat::with_candidates(candidates).await?;
        chat.says(Uuid::new_v4(), "one").await?;
        let ran = chat.host.ran();
        assert_eq!(ran.len(), 1, "{provider}");
        assert_eq!(ran[0].provider.as_deref(), Some(provider));
        assert_eq!(ran[0].model.as_deref(), model);
        assert_eq!(ran[0].mode, "normal");
        assert_eq!(ran[0].project, PERSONAL.to_string());
        let (_, project, source, stored) = chat.chats().await?.remove(0);
        assert_eq!((project, source.as_str()), (PERSONAL, provider));
        assert_eq!(stored.as_deref(), model);
    }
    Ok(())
}

#[tokio::test]
async fn without_an_agent_nothing_runs() -> Result<()> {
    let chat = Chat::new().await?;
    for settings in [json!({}), json!({"agent": " "}), json!({"agent": 7})] {
        let reply = chat
            .backend
            .run_turn(message(Uuid::new_v4(), "one", &settings));
        assert_eq!(reply.await?.as_deref(), Some(NO_AGENT), "{settings}");
    }
    assert!(chat.host.ran().is_empty());
    assert!(chat.chats().await?.is_empty());
    assert_eq!(chat.comms.texts(), [] as [&str; 0]);
    Ok(())
}

#[tokio::test]
async fn two_first_messages_at_once_store_one_chat() -> Result<()> {
    let chat = Chat::new().await?;
    let sender = Uuid::new_v4();
    let (first, second) = tokio::join!(chat.says(sender, "one"), chat.says(sender, "two"));
    assert_eq!(chat.chats().await?.len(), 1);
    // The later turn can interrupt the first before it reaches the host.
    let mut expected = Vec::new();
    if first.is_ok() {
        expected.push("answer: one");
    }
    if second.is_ok() {
        expected.push("answer: two");
    }
    assert!(!expected.is_empty(), "{first:?}, {second:?}");
    let mut answers = chat.comms.texts();
    answers.sort_unstable();
    assert_eq!(answers, expected, "{first:?}, {second:?}");

    // Hold a turn in the stream so this replacement must supersede an active turn.
    let active = chat.waiting(sender).await?;
    let superseded = chat.host.superseded.load(Ordering::SeqCst);
    chat.says(sender, "replacement").await?;
    assert_eq!(timeout(WAIT, active).await??, None);
    assert_eq!(chat.host.superseded.load(Ordering::SeqCst), superseded + 1);
    assert_eq!(chat.chats().await?.len(), 1);
    let mut answers = chat.comms.texts();
    assert_eq!(answers.pop().as_deref(), Some("answer: replacement"));
    answers.sort_unstable();
    assert_eq!(answers, expected);
    Ok(())
}

#[tokio::test]
async fn stop_and_status_answer_for_the_running_turn() -> Result<()> {
    let chat = Chat::with_candidates(json!([{"candidate": "codex/m-1"}])).await?;
    let sender = Uuid::new_v4();
    let status = async || {
        chat.backend
            .status(message(sender, "/status", &helper()))
            .await
    };
    let stop = async || {
        chat.backend
            .stop_turn(message(sender, "/stop", &helper()))
            .await
    };
    let says = |state: &str| Some(format!("Responder {state}. Provider: codex. Model: m-1."));
    assert_eq!(status().await?, says("idle"));
    assert_eq!(stop().await?.as_deref(), Some("No active turn."));
    assert!(chat.chats().await?.is_empty(), "a command stored a chat");

    let turn = chat.waiting(sender).await?;
    assert_eq!(status().await?, says("active"));
    assert_eq!(stop().await?.as_deref(), Some("Stopped the active turn."));
    ended(turn).await?;
    chat.host.finish.notify_one();
    assert_eq!(chat.host.stopped.lock().unwrap().len(), 1);
    assert_eq!(
        chat.comms.texts(),
        [] as [&str; 0],
        "a stopped turn answered"
    );
    assert_eq!(status().await?, says("idle"));
    assert_eq!(stop().await?.as_deref(), Some("No active turn."));
    assert_eq!(chat.chats().await?.len(), 1, "the stop ended the chat");

    let help = chat
        .backend
        .help(message(sender, "/help", &helper()))
        .await?;
    let commands = "Commands: /new, /reset, /stop, /status, /agent, /help";
    assert_eq!(help.as_deref(), Some(commands));
    let none = Chat::new().await?;
    let unnamed = none.backend.status(message(sender, "/status", &helper()));
    let expected = "Responder idle. Provider: claude. Model: provider default.";
    assert_eq!(unnamed.await?.as_deref(), Some(expected));
    Ok(())
}

/// `SLOW_STOP` blocks its thread, so the turn needs another one than the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_waits_for_a_stopped_turn_as_long_as_configured() -> Result<()> {
    const KEY: &str = "communications.chat_stop_timeout_seconds";
    let slow = "The active turn has not stopped yet. Please try again.";
    for (seconds, reply) in [(1, slow), (30, "Stopped the active turn.")] {
        let chat = Chat::with_setting(KEY, json!(seconds)).await?;
        let sender = Uuid::new_v4();
        let turn = chat.waiting(sender).await?;
        chat.host.stops_slowly.store(true, Ordering::SeqCst);
        let stop = chat
            .backend
            .stop_turn(message(sender, "/stop", &helper()))
            .await?;
        assert_eq!(stop.as_deref(), Some(reply), "{seconds}");
        ended(turn).await?;
    }
    Ok(())
}

/// The responder drops a turn's future when its lease ends.
#[tokio::test]
async fn a_dropped_turn_stops_the_agent_and_the_typing() -> Result<()> {
    let chat = Chat::new().await?;
    let start = Instant::now();
    let turn = chat.waiting(Uuid::new_v4()).await?;
    assert_eq!(chat.comms.typed_at(start).len(), 1);
    turn.abort();
    eventually("the agent stops", async || {
        Ok(chat.host.stopped.lock().unwrap().len() == 1)
    })
    .await?;
    chat.host.finish.notify_one();
    assert_eq!(chat.comms.texts(), [] as [&str; 0]);
    Ok(())
}

/// Both commands stop what runs. The next message starts a chat that knows nothing of the last,
/// in the configured mode.
#[tokio::test]
async fn new_and_reset_leave_the_old_chat_behind() -> Result<()> {
    for (command, text) in [
        ("/new", "Started a new conversation."),
        ("/reset", "Conversation reset."),
    ] {
        let chat = Chat::new().await?;
        let sender = Uuid::new_v4();
        let turn = chat.waiting(sender).await?;
        let context = message(sender, command, &helper());
        let reply = match command {
            "/new" => chat.backend.new_session(context).await?,
            _ => chat.backend.reset_session(context).await?,
        };
        assert_eq!(reply.as_deref(), Some(text));
        ended(turn).await?;
        chat.host.finish.notify_one();
        chat.says(sender, "two").await?;
        let ran = chat.host.ran();
        assert_eq!(ran.len(), 2, "{command}");
        assert_ne!(ran[0].session, ran[1].session, "{command}");
        assert_eq!(ran[1].mode, "normal", "{command}");
        assert_eq!(chat.host.ended(), [ran[0].session.clone()], "{command}");
        assert_eq!(chat.comms.texts(), ["answer: two"], "{command}");
        assert_eq!(chat.chats().await?.len(), 2, "{command}");
    }
    Ok(())
}

#[tokio::test]
async fn a_changed_project_starts_another_chat_there() -> Result<()> {
    let chat = Chat::new().await?;
    let sender = Uuid::new_v4();
    let turn = chat.waiting(sender).await?;
    let moved = json!({"agent": "helper", "project_id": chat.native.project.to_string()});
    chat.backend
        .run_turn(message(sender, "two", &moved))
        .await?;
    ended(turn).await?;
    chat.host.finish.notify_one();
    assert_eq!(chat.comms.texts(), ["answer: two"]);
    let ran = chat.host.ran();
    assert_eq!(ran.len(), 2);
    assert_ne!(ran[0].session, ran[1].session);
    assert_eq!(ran[1].project, chat.native.project.to_string());
    assert_eq!(chat.host.ended(), [ran[0].session.clone()]);
    assert_eq!(chat.chats().await?[1].1, chat.native.project);
    Ok(())
}

/// While the old turn may still run, the conversation keeps its chat and gets no other.
#[tokio::test]
async fn a_chat_that_does_not_end_is_kept() -> Result<()> {
    let chat = Chat::new().await?;
    let sender = Uuid::new_v4();
    chat.says(sender, "one").await?;
    chat.host.refuses_end.store(true, Ordering::SeqCst);
    let moved = json!({"agent": "helper", "project_id": chat.native.project.to_string()});
    let backend = &chat.backend;
    for (act, reply) in [
        (
            "/new",
            backend.new_session(message(sender, "/new", &helper())),
        ),
        (
            "/reset",
            backend.reset_session(message(sender, "/reset", &helper())),
        ),
        (
            "a new project",
            backend.run_turn(message(sender, "two", &moved)),
        ),
    ] {
        assert_eq!(reply.await?.as_deref(), Some(NOT_RESET), "{act}");
        assert_eq!(chat.chats().await?.len(), 1, "{act} stored another chat");
        assert_eq!(chat.host.ran().len(), 1, "{act}");
    }
    chat.host.refuses_end.store(false, Ordering::SeqCst);
    chat.says(sender, "three").await?;
    let ran = chat.host.ran();
    assert_eq!(ran[0].session, ran[1].session);
    Ok(())
}

/// The turn's authority is one session in one project, whatever the host makes of them.
#[tokio::test]
async fn a_chat_reaches_no_other_session_or_project() -> Result<()> {
    let elsewhere = Uuid::new_v4();
    for other in [(Some(elsewhere), None), (None, Some(elsewhere))] {
        let chat = Chat::new().await?;
        *chat.host.elsewhere.lock().unwrap() = Some(other);
        // It may be refused as an error or in words, but never in silence.
        let reply = chat.says(Uuid::new_v4(), "one").await;
        let told = !matches!(reply, Ok(None)) || !chat.comms.texts().is_empty();
        assert!(told, "{other:?}: the refusal is silent");
        assert_eq!(chat.host.ran(), [], "{other:?}");
    }
    Ok(())
}

/// The chat runtime tells a caller's turn the fixed text for the kind of failure.
#[tokio::test]
async fn a_failed_turn_is_told_once_by_its_kind() -> Result<()> {
    let other = "An error occurred. Check daemon logs for details.";
    let [rate, sign_in, time, connection] = PROVIDER_FAILURES.map(|(_, text)| text);
    for (content, private, topic) in [
        ("fail", other, GROUP_ERROR),
        ("fail: rate limit", rate, rate),
        ("fail: sign-in", sign_in, sign_in),
        ("fail: timeout", time, time),
        ("fail: connection", connection, connection),
    ] {
        for (place, text) in [(Place::Private, private), (Place::Topic, topic)] {
            let chat = Chat::new().await?;
            let mut failing = context(place, content);
            failing.responder_config = helper().as_object().cloned().unwrap_or_default();
            chat.backend.run_turn(failing).await?;
            assert_eq!(chat.comms.texts(), [text], "{content} in {place:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_lost_lease_stores_no_chat_and_sends_no_reply() -> Result<()> {
    for loss in Loss::ALL {
        let chat = Chat::new().await?;
        chat.says(Uuid::new_v4(), "one").await?;
        assert_eq!(
            chat.comms.texts(),
            ["answer: one"],
            "{loss:?}: with its lease"
        );
        let late = async { chat.says(Uuid::new_v4(), "two").await.ok() };
        chat.native.after_losing(loss, late).await?;
        assert_eq!(chat.chats().await?.len(), 1, "{loss:?}: a chat was stored");
        assert_eq!(chat.host.ran().len(), 1, "{loss:?}");
        assert_eq!(chat.comms.texts(), ["answer: one"], "{loss:?}");

        let chat = Chat::new().await?;
        let turn = chat.waiting(Uuid::new_v4()).await?;
        let finish = async {
            chat.host.finish.notify_one();
            ended(turn).await
        };
        chat.native.after_losing(loss, finish).await??;
        assert_eq!(
            chat.comms.texts(),
            [] as [&str; 0],
            "{loss:?}: a late reply"
        );
    }
    Ok(())
}

/// The daemon's composition with a chat host, and a channel whose private chats and group
/// admit the member.
async fn composed(name: &str) -> Result<(Native, Arc<Host>, ChannelConfig)> {
    let (native, host, channel, _) = composed_with_runtime(name).await?;
    Ok((native, host, channel))
}

async fn composed_with_runtime(
    name: &str,
) -> Result<(Native, Arc<Host>, ChannelConfig, Arc<ChatRuntime>)> {
    composed_with_speech(name, None).await
}

async fn composed_with_speech(
    name: &str,
    speech: Option<Arc<dyn TelegramReplySpeech>>,
) -> Result<(Native, Arc<Host>, ChannelConfig, Arc<ChatRuntime>)> {
    composed_over(name, speech, []).await
}

/// With `adapters` for the channels that are not Telegram's, in the order of their connects.
async fn composed_over(
    name: &str,
    speech: Option<Arc<dyn TelegramReplySpeech>>,
    adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
) -> Result<(Native, Arc<Host>, ChannelConfig, Arc<ChatRuntime>)> {
    let host = Arc::new(Host::default());
    let runtime = Arc::new(
        ChatRuntime::with_config_host(host.clone())
            .with_turn_host(host.clone())
            .with_decision_host(host.clone()),
    );
    let tts_enabled = speech.is_some();
    let inputs = OperatorIoInputs {
        chat_backend: Some(runtime.clone()),
        telegram_reply_speech: speech,
        ..Default::default()
    };
    let native = chatting_with_inputs(inputs, adapters).await?;
    let _ = host.pool.set(native.rig.pool.clone());
    let mut channel = telegram_channel(name, native.project);
    let group = json!({"allow_from": ["4200", "4999"], "require_mention": true});
    channel.config_json.extend([
        ("allow_from".into(), json!(["4200", "4999"])),
        ("groups".into(), json!({GROUP.to_string(): group})),
        (
            "responder".into(),
            json!({"enabled": true, "agent": "helper", "ack_reaction": "👀", "tts_enabled": tts_enabled}),
        ),
    ]);
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    native.lease(1).await?;
    Ok((native, host, channel, runtime))
}

#[derive(Default)]
struct ConfigFrames(Mutex<Vec<Value>>);

impl WsSender for ConfigFrames {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let result = match frame {
            WsFrame::Text(text) => serde_json::from_str(&text)
                .map(|value| self.0.lock().unwrap().push(value))
                .map_err(|_| WsSendRefused),
            WsFrame::Binary(_) => Err(WsSendRefused),
        };
        Box::pin(async move { result })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn telegram_reset_after_an_unsaved_plan_never_runs_the_next_message_in_normal() -> Result<()>
{
    let (native, host, channel, runtime) = composed_with_runtime("chat-reset-plan").await?;
    stored_session(&native, &channel, 901).await?;
    drained(&native).await?;
    let initial = host.ran();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].mode, "normal");
    let id = &initial[0].session;

    let frames = Arc::new(ConfigFrames::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: frames.clone(),
    };
    host.refuses_mode_save.store(true, Ordering::SeqCst);
    runtime
        .handle(
            &connection,
            "set_mode",
            json!({"type": "set_mode", "conversation_id": id, "mode": "plan"}),
        )
        .await
        .map_err(|_| anyhow::anyhow!("set_mode frame failed"))?;
    assert_eq!(frames.0.lock().unwrap()[0]["type"], "error");
    assert_eq!(
        runtime.live_configuration(id).context("live mode")?.mode,
        ChatMode::Normal
    );
    host.refuses_mode_save.store(false, Ordering::SeqCst);

    deliver_telegram_update(&native.rig, &channel, &message_of(MEMBER, 902, "/reset")).await?;
    drained(&native).await?;
    assert_eq!(native.sent("Conversation reset."), 1);
    assert_eq!(host.ended().as_slice(), std::slice::from_ref(id));
    assert_eq!(
        runtime
            .pending_configuration(id)
            .and_then(|pending| pending.mode)
            .as_deref(),
        Some("plan")
    );

    deliver_telegram_update(
        &native.rig,
        &channel,
        &message_of(MEMBER, 903, "after reset"),
    )
    .await?;
    drained(&native).await?;
    native.rig.activation.runtime().stop().await;
    let ran = host.ran();
    assert_eq!(ran.len(), 2, "{ran:?}");
    let next = &ran[1];
    assert_ne!(&next.session, id);
    assert!(
        next.content == "after reset" || next.content.ends_with("\n\nafter reset"),
        "{:?}",
        next.content
    );
    assert_eq!(next.mode, "plan");
    assert_eq!(native.sent("after reset"), 1);
    Ok(())
}

fn responder(native: &Native) -> Result<&CommunicationsResponder> {
    native
        .rig
        .activation
        .responder()
        .context("the composed responder")
}

async fn drained(native: &Native) -> Result<()> {
    let drained = timeout(WAIT, responder(native)?.drain()).await;
    drained.context("a turn goes on")
}

fn in_topic(id: i64, text: &str) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id,
            "message_thread_id": TOPIC,
            "is_topic_message": true,
            "chat": {"id": GROUP, "type": "supergroup"},
            "from": {"id": MEMBER},
            "text": text,
        },
    })
}

#[tokio::test]
async fn an_ordinary_message_is_answered_in_its_chat() -> Result<()> {
    let (native, host, channel) = composed("chat-private").await?;
    stored_session(&native, &channel, 901).await?;
    drained(&native).await?;
    let ran = host.ran();
    assert_eq!(ran.len(), 1);
    assert_eq!(
        (ran[0].content.as_str(), ran[0].agent.as_deref()),
        ("hello", Some("helper"))
    );
    let sends = native.sends();
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["chat_id"], json!(MEMBER.to_string()));
    assert_eq!(native.sent("answer: hello"), 1);
    assert_eq!(native.loopback.calls("sendChatAction").len(), 1);

    let reactions = native.loopback.calls("setMessageReaction");
    let shown: Vec<_> = reactions.iter().map(|body| &body["reaction"]).collect();
    assert_eq!(
        shown,
        [&json!([{"type": "emoji", "emoji": "👀"}]), &json!([])]
    );
    for body in &reactions {
        assert_eq!(body["chat_id"], json!(MEMBER.to_string()));
        assert_eq!(body["message_id"], json!(901));
    }

    // The reply is stored as the chat's own.
    let client = native.rig.pool.get().await?;
    let stored: String = client
        .query_one(
            "SELECT session_id::text FROM comms_messages \
             WHERE channel_id = $1 AND direction = 'outbound'",
            &[&channel.id],
        )
        .await?
        .get(0);
    assert_eq!(stored, ran[0].session);
    drop(client);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[derive(Default)]
struct ReplySpeech(Mutex<Vec<String>>);

impl TelegramReplySpeech for ReplySpeech {
    fn synthesize_ogg<'a>(
        &'a self,
        text: &'a str,
    ) -> BoxFut<'a, Result<Option<Vec<u8>>, TelegramReplySpeechError>> {
        Box::pin(async move {
            self.0.lock().unwrap().push(text.to_owned());
            if text.ends_with("hello") {
                Ok(Some(b"OggS fixture voice note".to_vec()))
            } else {
                Err(TelegramReplySpeechError)
            }
        })
    }
}

#[tokio::test]
async fn composed_telegram_chat_sends_a_voice_note_and_falls_back_to_one_text() -> Result<()> {
    let speech = Arc::new(ReplySpeech::default());
    let (native, host, channel, _) =
        composed_with_speech("chat-voice", Some(speech.clone())).await?;
    stored_session(&native, &channel, 901).await?;
    drained(&native).await?;
    let voice = native.loopback.calls("sendVoice");
    assert_eq!(voice.len(), 1);
    let form = voice[0].as_str().context("sendVoice multipart body")?;
    assert!(form.contains(&format!("name=\"chat_id\"\r\n\r\n{MEMBER}\r\n")));
    assert!(!form.contains("name=\"message_thread_id\""));
    assert!(native.sends().is_empty());

    session_after(&native, &channel, &message_of(MEMBER, 902, "again")).await?;
    drained(&native).await?;
    assert_eq!(native.loopback.calls("sendVoice").len(), 1);
    let ran = host.ran();
    assert_eq!(ran.len(), 2);
    assert!(ran[1].content.ends_with("\n\nagain"));
    let fallback = format!("answer: {}", ran[1].content);
    let sends = native.sends();
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["chat_id"], json!(MEMBER.to_string()));
    assert_eq!(native.sent(&fallback), 1, "{sends:?}");
    assert_eq!(
        *speech.0.lock().unwrap(),
        ["answer: hello".to_owned(), fallback]
    );
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn composed_telegram_voice_replies_in_the_admitted_topic() -> Result<()> {
    let (native, _, channel, _) =
        composed_with_speech("chat-voice-topic", Some(Arc::new(ReplySpeech::default()))).await?;
    session_after(&native, &channel, &in_topic(901, "@fixture_bot hello")).await?;
    drained(&native).await?;

    let voice = native.loopback.calls("sendVoice");
    assert_eq!(voice.len(), 1);
    let form = voice[0].as_str().context("sendVoice multipart body")?;
    assert!(form.contains(&format!("name=\"chat_id\"\r\n\r\n{GROUP}\r\n")));
    assert!(form.contains(&format!("name=\"message_thread_id\"\r\n\r\n{TOPIC}\r\n")));
    assert!(native.sends().is_empty());
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_topics_message_is_answered_in_the_topic() -> Result<()> {
    let (native, host, channel) = composed("chat-topic").await?;
    session_after(&native, &channel, &in_topic(901, "@fixture_bot hello")).await?;
    drained(&native).await?;
    assert_eq!(host.ran().len(), 1);
    let sends = native.sends();
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["chat_id"], json!(GROUP.to_string()));
    assert_eq!(sends[0]["message_thread_id"], json!(TOPIC));
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Only the web chat answers what a tool waits for. The sender's next message settles nothing and
/// becomes a turn of its own once the waiting one ends.
#[tokio::test]
async fn a_message_during_a_tool_wait_approves_nothing() -> Result<()> {
    let (native, host, channel) = composed("chat-wait").await?;
    responder(&native)?;
    session_after(&native, &channel, &message_of(MEMBER, 901, "wait")).await?;
    host.started().await?;
    session_after(&native, &channel, &message_of(MEMBER, 902, "approve")).await?;
    assert_eq!(host.ran().len(), 1, "the tool still waits");
    assert_eq!(native.sends(), [] as [Value; 0]);
    host.finish.notify_one();
    drained(&native).await?;
    let ran = host.ran();
    let contents: Vec<_> = ran.iter().map(|ran| ran.content.as_str()).collect();
    // The second message comes with the usual line on what the chat sent before it.
    let approve = format!(
        "Recent outbound messages in this conversation were sent from these sessions \
         (comms_messages.session_id): {}\n\napprove",
        ran[0].session
    );
    assert_eq!(contents, ["wait", approve.as_str()]);
    assert_eq!(ran[0].session, ran[1].session);
    assert_eq!(*host.stopped.lock().unwrap(), [] as [String; 0]);
    assert!(!host.decided.load(Ordering::SeqCst), "a decision was given");
    assert_eq!(native.sent("answer: wait"), 1);
    // The host answers with the whole prompt, so the usual line stands before the word.
    assert_eq!(native.sent("approve"), 1);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The responder is the only way to a chat turn, so what it refuses reaches none.
#[tokio::test]
async fn a_refused_message_reaches_no_chat() -> Result<()> {
    let (native, host, channel) = composed("chat-refused").await?;
    responder(&native)?;
    // A group message that does not name the bot, and a sender whom nothing admits.
    deliver_telegram_update(&native.rig, &channel, &in_topic(901, "hello all")).await?;
    let stranger = json!({
        "update_id": 902,
        "message": {
            "message_id": 902,
            "chat": {"id": 5999, "type": "private"},
            "from": {"id": 5999},
            "text": "hello",
        },
    });
    deliver_telegram_update(&native.rig, &channel, &stranger).await?;
    drained(&native).await?;
    assert_eq!(host.ran(), []);
    assert_eq!(native.sends(), [] as [Value; 0]);
    let client = native.rig.pool.get().await?;
    let chats: i64 = client
        .query_one(
            "SELECT count(*) FROM sessions WHERE session_type = 'web_chat' AND machine_id = $1",
            &[&native.rig.machine],
        )
        .await?
        .get(0);
    assert_eq!(chats, 0);
    drop(client);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The answer to a comms session's own decision is one turn of its chat. When that turn fails,
/// the decision says so.
#[tokio::test]
async fn an_answered_decision_runs_in_the_chat_and_shows_its_status() -> Result<()> {
    let (native, host, channel) = composed("chat-decision").await?;
    let pool = &native.rig.pool;
    let fence = pool.capture_fence().write_fence_for(pool)?;
    responder(&native)?.bind_lease(&fence).await;
    let session = stored_session(&native, &channel, 901).await?;
    drained(&native).await?;
    let (source, approve) = approval(&native, &channel, session, MEMBER, None).await?;
    // Telegram takes no reply, which fails the turn. It still takes the edit of the decision.
    native.loopback.requests.lock().unwrap().refuse_sends = true;
    let press = approve.pressed(&native, MEMBER, MEMBER, None)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    eventually("the decision shows its answer's outcome", async || {
        let shown = native.edits();
        let text = |body: &Value| body["text"].as_str().unwrap_or_default().contains("failed");
        Ok(shown.iter().any(text))
    })
    .await?;
    let ran = host.ran();
    assert_eq!(ran.len(), 2, "the message and its decision's answer");
    assert_eq!(ran[0].session, ran[1].session);
    let client = native.rig.pool.get().await?;
    let decision: Value = client
        .query_one(
            "SELECT metadata_json FROM comms_messages WHERE id = $1",
            &[&source],
        )
        .await?
        .get(0);
    assert_eq!(decision["callback_state"], json!("answered"));
    drop(client);
    native.rig.activation.runtime().stop().await;
    Ok(())
}
