//! Telegram conversations bind to one holding session each, as the binding part of
//! `src/gobby/communications/manager.py` binds them, and the three binding MCP tools answer as
//! `src/gobby/mcp_proxy/tools/communications.py` does.
//!
//! The communications manager, store and session manager are one in-memory fake: Python's
//! `MagicMock` call records are read here from the fake's ordered call log. Python's string
//! ids (`"session-a"`, `"project-1"`) are fixed UUIDs, since the native ids are UUIDs. Where a
//! Python test also exercises status transitions, fallback, inbound routing or outbound
//! metadata, only its binding assertions are ported (the rest belongs to later items).
//!
//! | Native test | Python source |
//! |---|---|
//! | `attachment_requires_project_ownership_before_target_writes` | `tests/communications/test_communications_manager.py::test_attachment_requires_project_ownership_before_target_writes` |
//! | `attachment_sets_destination_and_rejects_second_holder` | `test_communications_manager.py::test_attachment_sets_outbound_destination_and_rejects_second_holder` (binding half; outbound metadata dropped) |
//! | `concurrent_attachment_claims_have_one_holder` | `test_communications_manager.py::test_concurrent_attachment_claims_have_one_holder` |
//! | `switch_replaces_holder_atomically` | `test_communications_manager.py::test_switch_telegram_conversation_replaces_holder_atomically` |
//! | `telegram_target_survives_restart` | `test_communications_manager.py::test_telegram_target_survives_manager_restart` |
//! | `registered_dm_survives_expiry_and_restart` | `test_communications_manager.py::test_registered_dm_survives_resume_and_daemon_restart` (binding half; inbound routing and transition handler dropped) |
//! | `explicit_detach_releases_the_conversation` | `test_communications_manager.py::test_operator_registration_releases_on_request_or_session_end[explicit-detach]` (binding half) |
//! | `comms_and_web_chat_sessions_cannot_attach` | `tests/communications/test_operator_dm_routing.py::test_web_chat_cannot_take_operator_attachment`, plus the other cases of the same check in `_attach_conversation_unchecked` |
//! | `restore_takes_only_dm_and_topic_targets` | `manager.py::_restore_telegram_targets` (source), and the restore half of `test_operator_dm_routing.py::test_restart_replaces_persisted_web_chat_target` |
//! | `stale_holder_is_kept_but_not_live` | `test_communications_manager.py::test_native_clear_keeps_dm_attachment_on_previous_session` (binding half) |
//! | `group_attachment_is_not_persisted` | native-only, from `_attach_conversation_unchecked`'s `kind in {"dm", "topic"}` branch |
//! | `malformed_conversation_ids_are_refused` | native-only, from `_attach_conversation_unchecked`'s id check |
//! | `clear_only_while_the_expected_holder_holds` | native-only, from `clear_conversation_target` and its `telegram_fallback.py::_clear_if_ended` consumer |
//! | `detach_refuses_a_non_holder_and_an_unknown_channel` | native-only, from `detach_conversation` |
//! | `another_session_takes_over_an_ended_holder` | native-only, from `_attach_conversation_unchecked`'s live holder check |
//! | `attach_switch_detach_reattach_sequence` | `test_communications_manager.py::test_attached_operator_message_routes_to_holder_then_queues` (binding half; inbound routing dropped) |
//! | `a_session_holds_one_conversation` | native-only, from `_attach_conversation_unchecked`'s raw scan |
//! | `failed_switch_restores_the_previous_holder` | native-only, from `switch_conversation`'s rollback |
//! | `remove_if_held_removes_only_the_named_holder` | native-only, the raw `pop` of `telegram_fallback.py:113-123` |
//! | `attach_requires_an_active_telegram_channel` | native-only, from `attach_conversation`/`switch_conversation` channel lookups |
//! | `new_holder_records_mirror_offset_and_cancels_once` | native-only, from `_attach_conversation_unchecked`'s offset and cancel branches |
//! | `list_names_the_channel_and_skips_a_missing_row` | list half of `test_communications_manager.py::test_operator_registration_sends_confirmation_and_replies_directly`; the missing-row skip is native-only, from `list_conversation_attachments` |
//! | `descriptors_and_recorded_empty_list_match_python` | `tests/contracts/v3/comms_mcp_list_conversation_attachments.json`, `mcp_proxy/tools/communications.py` descriptors |
//! | `calls_without_session_context_answer_the_recorded_refusal` | `tests/contracts/v3/comms_mcp_attach_conversation.json`, `comms_mcp_detach_conversation.json` |
//! | `attach_and_detach_use_caller_session` | `tests/mcp_proxy/tools/test_mcp_proxy_tools_communications.py::test_attach_and_detach_use_caller_session`, the list half of `test_operator_conversation_discovery_tools`, and the result shapes of `comms_ext_mcp_attach_conversation_ok.json` / `comms_ext_mcp_detach_conversation_ok.json` |
//! | `tool_refusals_carry_python_text` | native-only, the `except ValueError` branches of the MCP wrappers |
//! | `stored_targets_keep_python_shape` | `test_communications_manager.py::test_atomic_channel_config_update_preserves_telegram_target` (the set half; `merge_channel_config` is not ported), needs the test hub |

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;
#[path = "attachments/stored_start.rs"]
mod stored_start;

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_comms::attachments::tools::AttachmentTools;
use gobby_comms::attachments::{
    BindingComms, BindingError, BindingSession, ConversationAttachment, ConversationBindings,
    RawBinding, Refusal, TELEGRAM_AGENT_TARGETS, TranscriptPoint,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::store::{self, StoreError};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::{Barrier, Notify};
use uuid::Uuid;

const CHANNEL_ID: Uuid = Uuid::from_u128(0x33333333_3333_4333_8333_333333333333);
const CHANNEL: &str = "telegram-main";
/// Python's `"project-1"`, the channel's operator project.
const PROJECT_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_222222222222);
/// Python's `"chat-project"`, the responder's project.
const CHAT_PROJECT_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_2222222222c4);
/// Python's `"caller-project"`.
const CALLER_PROJECT_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_2222222222ca);
/// Python's `"foreign-project"`.
const FOREIGN_PROJECT_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_2222222222f0);
/// Python's `"other-foreign-project"`.
const OTHER_FOREIGN_PROJECT_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_2222222222f1);
/// Python's holder `11111111-...`, also `"session-a"`.
const HOLDER: Uuid = Uuid::from_u128(0x11111111_1111_4111_8111_111111111111);
/// Python's `"session-b"`.
const OTHER: Uuid = Uuid::from_u128(0x44444444_4444_4444_8444_444444444444);
/// Python's `"lane"`.
const LANE: Uuid = Uuid::from_u128(0x55555555_5555_4555_8555_555555555555);

const TRANSCRIPT: &str = "/transcripts/holder.jsonl";

const LIST_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_list_conversation_attachments.json");
const ATTACH_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_attach_conversation.json");
const DETACH_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_detach_conversation.json");

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One persistence or transcript call the bindings made, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    SetTarget {
        channel_id: Uuid,
        conversation_id: String,
        session_id: Option<Uuid>,
        retire_sessions: Vec<Uuid>,
    },
    Cancel(Uuid),
}

fn set_target(conversation_id: &str, session_id: Option<Uuid>, retire_sessions: &[Uuid]) -> Call {
    Call::SetTarget {
        channel_id: CHANNEL_ID,
        conversation_id: conversation_id.to_owned(),
        session_id,
        retire_sessions: retire_sessions.to_vec(),
    }
}

#[derive(Default)]
struct World {
    /// The manager's loaded channels (Python's `_channel_by_name`).
    active: Vec<ChannelConfig>,
    /// The channel rows (Python's store).
    stored: Vec<ChannelConfig>,
    sessions: HashMap<Uuid, BindingSession>,
    transcript_sizes: HashMap<String, u64>,
    calls: Vec<Call>,
    fail_target_writes: bool,
    fail_cancels: bool,
    /// Holds each target write after it has landed (a detached store writer that has
    /// committed while its caller still waits on it).
    target_gate: Option<Arc<Gate>>,
    /// Holds each cancel before it runs.
    cancel_gate: Option<Arc<Gate>>,
}

/// A point a fake call announces on `entered`, then waits at until `release`.
#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

async fn pass(gate: Option<Arc<Gate>>) {
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
}

struct Fake {
    world: Mutex<World>,
    /// When set, each of the first two session lookups waits here (Python's
    /// `threading.Barrier(2)` on each thread's first `sessions.get`).
    barrier: Option<Barrier>,
    lookups: AtomicUsize,
}

impl Fake {
    fn new(channel: ChannelConfig, barrier: Option<Barrier>) -> Self {
        let world = World {
            active: vec![channel.clone()],
            stored: vec![channel],
            ..World::default()
        };
        Self {
            world: Mutex::new(world),
            barrier,
            lookups: AtomicUsize::new(0),
        }
    }
}

/// The store's `jsonb_set` of one target key, which creates the map when it is missing.
fn apply_target(channel: &mut ChannelConfig, conversation_id: &str, session_id: Option<Uuid>) {
    let targets = channel
        .config_json
        .entry(TELEGRAM_AGENT_TARGETS)
        .or_insert_with(|| json!({}));
    if let Some(targets) = targets.as_object_mut() {
        match session_id {
            Some(id) => {
                targets.insert(conversation_id.to_owned(), json!(id.to_string()));
            }
            None => {
                targets.remove(conversation_id);
            }
        }
    }
}

impl BindingComms for Fake {
    fn active_channel<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let found = lock(&self.world)
                .active
                .iter()
                .find(|channel| channel.name == name)
                .cloned();
            Ok(found)
        })
    }

    fn stored_channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let found = lock(&self.world)
                .stored
                .iter()
                .find(|channel| channel.name == name)
                .cloned();
            Ok(found)
        })
    }

    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let found = lock(&self.world)
                .stored
                .iter()
                .find(|channel| channel.id == channel_id)
                .cloned();
            Ok(found)
        })
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>> {
        Box::pin(async move {
            if let Some(barrier) = &self.barrier
                && self.lookups.fetch_add(1, Ordering::SeqCst) < 2
            {
                barrier.wait().await;
            }
            let found = lock(&self.world).sessions.get(&session_id).cloned();
            Ok(found)
        })
    }

    fn set_telegram_agent_target<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
        _start: Option<TranscriptPoint>,
        retire_sessions: &'a [Uuid],
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let cancel_gate = if retire_sessions.is_empty() {
                None
            } else {
                lock(&self.world).cancel_gate.clone()
            };
            pass(cancel_gate).await;
            let gate = {
                let mut guard = lock(&self.world);
                let world = &mut *guard;
                world.calls.push(Call::SetTarget {
                    channel_id,
                    conversation_id: conversation_id.to_owned(),
                    session_id,
                    retire_sessions: retire_sessions.to_vec(),
                });
                if world.fail_target_writes || (world.fail_cancels && !retire_sessions.is_empty()) {
                    return Err(StoreError::Direction);
                }
                for channel in world.stored.iter_mut().chain(world.active.iter_mut()) {
                    if channel.id == channel_id {
                        apply_target(channel, conversation_id, session_id);
                    }
                }
                world.target_gate.clone()
            };
            pass(gate).await;
            Ok(())
        })
    }

    fn store_telegram_agent_start<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: Uuid,
        _: TranscriptPoint,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        unreachable!("no session restored here has a transcript")
    }

    fn cancel_transcript_messages(&self, session_id: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let gate = lock(&self.world).cancel_gate.clone();
            pass(gate).await;
            let mut world = lock(&self.world);
            world.calls.push(Call::Cancel(session_id));
            if world.fail_cancels {
                return Err(StoreError::Direction);
            }
            Ok(())
        })
    }

    fn transcript_point<'a>(
        &'a self,
        transcript_path: &'a str,
    ) -> BoxFut<'a, Option<TranscriptPoint>> {
        Box::pin(async move {
            let offset = lock(&self.world)
                .transcript_sizes
                .get(transcript_path)
                .copied()?;
            Some(TranscriptPoint {
                device: 1,
                inode: 2,
                offset,
            })
        })
    }
}

struct Harness {
    fake: Arc<Fake>,
    bindings: Arc<ConversationBindings>,
}

impl Harness {
    fn new(channel: ChannelConfig) -> Self {
        Self::over(Arc::new(Fake::new(channel, None)))
    }

    fn over(fake: Arc<Fake>) -> Self {
        let comms: Arc<dyn BindingComms> = fake.clone();
        Self {
            fake,
            bindings: Arc::new(ConversationBindings::new(comms)),
        }
    }

    /// A new daemon process: fresh bindings over the same store and sessions.
    fn restart(&self) -> Self {
        Self::over(Arc::clone(&self.fake))
    }

    fn world(&self) -> MutexGuard<'_, World> {
        lock(&self.fake.world)
    }

    fn add_session(&self, session: BindingSession) {
        self.world().sessions.insert(session.id, session);
    }

    fn set_status(&self, session_id: Uuid, status: &str) {
        if let Some(session) = self.world().sessions.get_mut(&session_id) {
            status.clone_into(&mut session.status);
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.world().calls.clone()
    }

    fn stored_channel(&self) -> ChannelConfig {
        self.world()
            .stored
            .iter()
            .find(|channel| channel.id == CHANNEL_ID)
            .cloned()
            .expect("the channel row")
    }

    fn stored_targets(&self) -> Value {
        self.stored_channel()
            .config_json
            .get(TELEGRAM_AGENT_TARGETS)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn start_offset(&self, session_id: Uuid) -> Option<u64> {
        self.bindings
            .attachment_start(session_id)
            .map(|start| start.offset)
    }

    async fn live(&self, conversation_id: &str) -> Option<Uuid> {
        self.bindings
            .attached_session(CHANNEL_ID, conversation_id)
            .await
            .expect("attached_session answers")
    }

    async fn destination(&self, session_id: Uuid) -> Option<String> {
        self.bindings
            .attached_destination(CHANNEL_ID, session_id)
            .await
            .expect("attached_destination answers")
    }

    async fn attach(&self, conversation_id: &str, session_id: Uuid) {
        let result = self
            .bindings
            .attach_conversation(CHANNEL, conversation_id, session_id)
            .await;
        assert!(result.is_ok(), "attach {conversation_id}: {result:?}");
    }
}

/// A Telegram channel whose operator project is [`PROJECT_ID`].
fn telegram_channel() -> ChannelConfig {
    let mut config_json = Map::new();
    config_json.insert("allow_from".to_owned(), json!(["42"]));
    config_json.insert(
        "operator_project_id".to_owned(),
        json!(PROJECT_ID.to_string()),
    );
    ChannelConfig {
        id: CHANNEL_ID,
        channel_type: "telegram".to_owned(),
        name: CHANNEL.to_owned(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

/// An active terminal session (Python's `MagicMock(status="active", source="claude")`).
fn session(id: Uuid, project_id: Uuid) -> BindingSession {
    BindingSession {
        id,
        status: "active".to_owned(),
        source: "claude".to_owned(),
        session_type: None,
        project_id: Some(project_id),
        transcript_path: None,
    }
}

fn refusal<T>(result: &Result<T, BindingError>) -> Option<Refusal> {
    match result {
        Err(BindingError::Refused(refusal)) => Some(*refusal),
        _ => None,
    }
}

fn raw_keys(bindings: &ConversationBindings) -> BTreeSet<(String, Uuid, bool)> {
    bindings
        .raw_bindings()
        .into_iter()
        .map(|binding| (binding.conversation_id, binding.session_id, binding.managed))
        .collect()
}

#[tokio::test]
async fn attachment_requires_project_ownership_before_target_writes() {
    for ownership in ["operator", "chat", "foreign", "missing", "malformed"] {
        let mut channel = telegram_channel();
        channel.config_json.remove("operator_project_id");
        let caller = json!(CALLER_PROJECT_ID.to_string());
        match ownership {
            "operator" => {
                channel
                    .config_json
                    .insert("operator_project_id".to_owned(), caller);
            }
            "chat" => {
                channel
                    .config_json
                    .insert("responder".to_owned(), json!({"project_id": caller}));
            }
            "foreign" => {
                channel.config_json.insert(
                    "operator_project_id".to_owned(),
                    json!(FOREIGN_PROJECT_ID.to_string()),
                );
                channel.config_json.insert(
                    "responder".to_owned(),
                    json!({"project_id": OTHER_FOREIGN_PROJECT_ID.to_string()}),
                );
            }
            "malformed" => {
                channel
                    .config_json
                    .insert("operator_project_id".to_owned(), json!([caller.clone()]));
                channel.config_json.insert(
                    "responder".to_owned(),
                    json!({"project_id": {"value": caller}}),
                );
            }
            _ => {}
        }
        let harness = Harness::new(channel);
        harness.add_session(session(HOLDER, CALLER_PROJECT_ID));
        let before = harness.stored_channel().config_json;

        let result = harness
            .bindings
            .attach_conversation(CHANNEL, "dm:42", HOLDER)
            .await;

        if matches!(ownership, "operator" | "chat") {
            assert!(result.is_ok(), "{ownership}: {result:?}");
            let writes: Vec<Call> = harness
                .calls()
                .into_iter()
                .filter(|call| matches!(call, Call::SetTarget { .. }))
                .collect();
            assert_eq!(
                writes,
                vec![set_target("dm:42", Some(HOLDER), &[HOLDER])],
                "{ownership}"
            );
            assert_eq!(harness.live("dm:42").await, Some(HOLDER), "{ownership}");
        } else {
            assert_eq!(
                refusal(&result),
                Some(Refusal::ProjectOwnership),
                "{ownership}: {result:?}"
            );
            assert_eq!(harness.calls(), Vec::<Call>::new(), "{ownership}");
            assert_eq!(harness.stored_channel().config_json, before, "{ownership}");
            assert!(harness.bindings.raw_bindings().is_empty(), "{ownership}");
        }
    }
}

#[tokio::test]
async fn attachment_sets_destination_and_rejects_second_holder() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(OTHER, PROJECT_ID));

    harness.attach("topic:99:7", HOLDER).await;
    let second = harness
        .bindings
        .attach_conversation(CHANNEL, "topic:99:7", OTHER)
        .await;

    assert_eq!(
        refusal(&second),
        Some(Refusal::HeldByAnotherSession),
        "{second:?}"
    );
    assert_eq!(
        Refusal::HeldByAnotherSession.to_string(),
        "Conversation is already attached to another live session"
    );
    assert_eq!(
        harness.destination(HOLDER).await.as_deref(),
        Some("topic:99:7")
    );
    assert_eq!(harness.live("topic:99:7").await, Some(HOLDER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_attachment_claims_have_one_holder() {
    let fake = Arc::new(Fake::new(telegram_channel(), Some(Barrier::new(2))));
    let harness = Harness::over(fake);
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(OTHER, PROJECT_ID));
    let claim = |session_id: Uuid| {
        let bindings = Arc::clone(&harness.bindings);
        tokio::spawn(async move {
            bindings
                .attach_conversation(CHANNEL, "dm:99", session_id)
                .await
        })
    };
    let first = claim(HOLDER);
    let second = claim(OTHER);

    let joined = tokio::time::timeout(Duration::from_secs(5), async move {
        (first.await, second.await)
    })
    .await
    .expect("both claims finish: the preliminary checks run outside the gate");
    let results = [
        joined.0.expect("the first claim joins"),
        joined.1.expect("the second claim joins"),
    ];

    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| refusal(*result) == Some(Refusal::HeldByAnotherSession))
            .count(),
        1,
        "{results:?}"
    );
}

#[tokio::test]
async fn switch_replaces_holder_atomically() {
    for lane_project in [PROJECT_ID, FOREIGN_PROJECT_ID] {
        let mut channel = telegram_channel();
        channel.config_json.insert(
            "responder".to_owned(),
            json!({"project_id": CHAT_PROJECT_ID.to_string()}),
        );
        let harness = Harness::new(channel);
        harness.add_session(session(HOLDER, PROJECT_ID));
        harness.add_session(session(LANE, lane_project));
        harness.attach("dm:99", HOLDER).await;
        let attach_calls = harness.calls().len();

        let switched = harness
            .bindings
            .switch_conversation(CHANNEL, CHANNEL_ID, "dm:99", LANE)
            .await;

        assert!(switched.is_ok(), "{lane_project}: {switched:?}");
        assert_eq!(harness.live("dm:99").await, Some(LANE));
        assert_eq!(harness.destination(HOLDER).await, None);
        assert_eq!(harness.destination(LANE).await.as_deref(), Some("dm:99"));
        // The target mutation retires both the incoming and displaced queues.
        assert_eq!(
            harness.calls()[attach_calls..],
            [set_target("dm:99", Some(LANE), &[LANE, HOLDER])],
            "{lane_project}"
        );
        assert_eq!(harness.stored_targets(), json!({"dm:99": LANE.to_string()}));
    }
}

#[tokio::test]
async fn telegram_target_survives_restart() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(LANE, PROJECT_ID));

    let switched = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, "dm:99", LANE)
        .await;
    assert!(switched.is_ok(), "{switched:?}");
    assert_eq!(harness.stored_targets(), json!({"dm:99": LANE.to_string()}));

    let restarted = harness.restart();
    let restored = restarted
        .bindings
        .restore_telegram_targets(&harness.stored_channel())
        .await;

    assert_eq!(restored, vec![LANE]);
    assert_eq!(restarted.live("dm:99").await, Some(LANE));
}

#[tokio::test]
async fn registered_dm_survives_expiry_and_restart() {
    for event in ["resume", "restart", "resume-after-restart"] {
        let first = Harness::new(telegram_channel());
        first.add_session(session(HOLDER, PROJECT_ID));
        first.attach("dm:42", HOLDER).await;
        assert_eq!(
            first.stored_targets(),
            json!({"dm:42": HOLDER.to_string()}),
            "{event}"
        );
        let mut harness = first;

        if event != "restart" {
            harness.set_status(HOLDER, "expired");
            assert_eq!(harness.live("dm:42").await, None, "{event}");
            assert_eq!(
                harness.bindings.raw_holder(CHANNEL_ID, "dm:42"),
                Some(HOLDER)
            );
        }

        if event != "resume" {
            let restarted = harness.restart();
            let restored = restarted
                .bindings
                .restore_telegram_targets(&harness.stored_channel())
                .await;
            assert_eq!(restored, vec![HOLDER], "{event}");
            assert_eq!(
                restarted.bindings.raw_holder(CHANNEL_ID, "dm:42"),
                Some(HOLDER),
                "{event}"
            );
            harness = restarted;
        }

        if event != "restart" {
            harness.set_status(HOLDER, "active");
        }
        assert_eq!(harness.live("dm:42").await, Some(HOLDER), "{event}");

        let detached = harness
            .bindings
            .detach_conversation(CHANNEL, "dm:42", HOLDER)
            .await;
        assert!(detached.is_ok(), "{event}: {detached:?}");
        assert_eq!(harness.stored_targets(), json!({}), "{event}");
        let again = harness.restart();
        let restored = again
            .bindings
            .restore_telegram_targets(&harness.stored_channel())
            .await;
        assert_eq!(restored, Vec::<Uuid>::new(), "{event}");
        assert_eq!(again.live("dm:42").await, None, "{event}");
    }
}

#[tokio::test]
async fn explicit_detach_releases_the_conversation() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;

    let detached = harness
        .bindings
        .detach_conversation(CHANNEL, "dm:42", HOLDER)
        .await;

    assert!(detached.is_ok(), "{detached:?}");
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "dm:42"), None);
    let listed = harness
        .bindings
        .list_conversation_attachments()
        .await
        .expect("the list answers");
    assert_eq!(listed, Vec::<ConversationAttachment>::new());
    assert_eq!(harness.destination(HOLDER).await, None);
}

#[tokio::test]
async fn comms_and_web_chat_sessions_cannot_attach() {
    let web_chat_type = BindingSession {
        session_type: Some("web_chat".to_owned()),
        source: "codex".to_owned(),
        ..session(HOLDER, PROJECT_ID)
    };
    let cases = [
        ("web_chat session type", Some(web_chat_type)),
        (
            "comms source",
            Some(BindingSession {
                source: "comms".to_owned(),
                ..session(HOLDER, PROJECT_ID)
            }),
        ),
        (
            "web-chat source",
            Some(BindingSession {
                source: "web-chat".to_owned(),
                ..session(HOLDER, PROJECT_ID)
            }),
        ),
        (
            "web_chat source",
            Some(BindingSession {
                source: "web_chat".to_owned(),
                ..session(HOLDER, PROJECT_ID)
            }),
        ),
        (
            "expired",
            Some(BindingSession {
                status: "expired".to_owned(),
                ..session(HOLDER, PROJECT_ID)
            }),
        ),
        ("missing", None),
    ];
    for (case, held) in cases {
        let harness = Harness::new(telegram_channel());
        if let Some(held) = held {
            harness.add_session(held);
        }

        let result = harness
            .bindings
            .attach_conversation(CHANNEL, "dm:42", HOLDER)
            .await;

        assert_eq!(
            refusal(&result),
            Some(Refusal::LiveSessionRequired),
            "{case}: {result:?}"
        );
        assert_eq!(harness.live("dm:42").await, None, "{case}");
        assert_eq!(harness.calls(), Vec::<Call>::new(), "{case}");
    }
}

#[tokio::test]
async fn restore_takes_only_dm_and_topic_targets() {
    let mut channel = telegram_channel();
    channel.config_json.insert(
        TELEGRAM_AGENT_TARGETS.to_owned(),
        json!({
            "dm:1001": HOLDER.to_string(),
            "topic:1002:7": OTHER.to_string(),
            "topic:1003": LANE.to_string(),
            "dm:1004": HOLDER.to_string(),
            "group:1005": OTHER.to_string(),
            "dm:": OTHER.to_string(),
            "chat:1006": OTHER.to_string(),
            "bare": OTHER.to_string(),
            "dm:1007": 7,
            "dm:1008": "not-a-session-uuid",
        }),
    );
    let harness = Harness::new(channel.clone());
    // A persisted web-chat holder is restored as is; the status reconcile replaces it later.
    harness.add_session(BindingSession {
        session_type: Some("web_chat".to_owned()),
        ..session(HOLDER, PROJECT_ID)
    });

    let restored = harness.bindings.restore_telegram_targets(&channel).await;

    assert_eq!(
        restored.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([HOLDER, OTHER, LANE])
    );
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([
            ("dm:1001".to_owned(), HOLDER, true),
            ("dm:1004".to_owned(), HOLDER, true),
            ("topic:1002:7".to_owned(), OTHER, true),
            ("topic:1003".to_owned(), LANE, true),
        ])
    );
    assert_eq!(
        harness.calls(),
        Vec::<Call>::new(),
        "restore writes nothing"
    );

    let mut slack = telegram_channel();
    slack.id = Uuid::from_u128(0x33333333_3333_4333_8333_3333333333aa);
    slack.channel_type = "slack".to_owned();
    let other = Harness::new(slack.clone());
    assert_eq!(
        other.bindings.restore_telegram_targets(&slack).await,
        Vec::<Uuid>::new()
    );
    assert!(other.bindings.raw_bindings().is_empty());
}

#[tokio::test]
async fn stale_holder_is_kept_but_not_live() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;

    harness.set_status(HOLDER, "expired");

    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "dm:42"),
        Some(HOLDER)
    );
    assert_eq!(
        harness.bindings.raw_bindings(),
        vec![RawBinding {
            channel_id: CHANNEL_ID,
            conversation_id: "dm:42".to_owned(),
            session_id: HOLDER,
            managed: true,
        }]
    );
    assert_eq!(harness.live("dm:42").await, None);
    assert_eq!(harness.destination(HOLDER).await, None);
    let listed = harness
        .bindings
        .list_conversation_attachments()
        .await
        .expect("the list answers");
    assert_eq!(listed, Vec::<ConversationAttachment>::new());
    assert_eq!(
        harness.stored_targets(),
        json!({"dm:42": HOLDER.to_string()})
    );
}

#[tokio::test]
async fn group_attachment_is_not_persisted() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));

    harness.attach("group:99", HOLDER).await;

    assert_eq!(harness.calls(), vec![Call::Cancel(HOLDER)]);
    assert_eq!(harness.stored_targets(), Value::Null);
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([("group:99".to_owned(), HOLDER, false)])
    );
    assert_eq!(
        harness.destination(HOLDER).await.as_deref(),
        Some("group:99")
    );

    let cleared = harness
        .bindings
        .clear_conversation_target(CHANNEL, "group:99", HOLDER)
        .await;
    assert!(matches!(cleared, Ok(true)), "{cleared:?}");
    assert!(
        !harness
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetTarget { .. })),
        "a group target is never written"
    );
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "group:99"), None);
}

#[tokio::test]
async fn malformed_conversation_ids_are_refused() {
    for conversation_id in [
        "dm",
        "dm:",
        "dm:1:2",
        "group:",
        "group:1:2",
        "topic:1",
        "topic:1:",
        "topic::2",
        "topic:1:2:3",
        "chat:1",
        ":1",
    ] {
        let harness = Harness::new(telegram_channel());
        harness.add_session(session(HOLDER, PROJECT_ID));

        let result = harness
            .bindings
            .attach_conversation(CHANNEL, conversation_id, HOLDER)
            .await;

        assert_eq!(
            refusal(&result),
            Some(Refusal::MalformedConversation),
            "{conversation_id}: {result:?}"
        );
        assert_eq!(harness.calls(), Vec::<Call>::new(), "{conversation_id}");
        assert!(
            harness.bindings.raw_bindings().is_empty(),
            "{conversation_id}"
        );
    }
}

#[tokio::test]
async fn clear_only_while_the_expected_holder_holds() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;
    let after_attach = harness.calls();

    let wrong = harness
        .bindings
        .clear_conversation_target(CHANNEL, "dm:42", OTHER)
        .await;
    assert!(matches!(wrong, Ok(false)), "{wrong:?}");
    assert_eq!(harness.calls(), after_attach);
    let unknown = harness
        .bindings
        .clear_conversation_target("no-such-channel", "dm:42", HOLDER)
        .await;
    assert!(matches!(unknown, Ok(false)), "{unknown:?}");

    // An ended holder is still cleared: the check is on the raw holder.
    harness.set_status(HOLDER, "expired");
    let cleared = harness
        .bindings
        .clear_conversation_target(CHANNEL, "dm:42", HOLDER)
        .await;

    assert!(matches!(cleared, Ok(true)), "{cleared:?}");
    let mut expected = after_attach;
    expected.push(set_target("dm:42", None, &[HOLDER]));
    assert_eq!(harness.calls(), expected);
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "dm:42"), None);
    assert!(harness.bindings.raw_bindings().is_empty());
    assert_eq!(harness.stored_targets(), json!({}));
}

#[tokio::test]
async fn detach_refuses_a_non_holder_and_an_unknown_channel() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(OTHER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;

    let by_other = harness
        .bindings
        .detach_conversation(CHANNEL, "dm:42", OTHER)
        .await;
    assert_eq!(
        refusal(&by_other),
        Some(Refusal::NotAttachedToSession),
        "{by_other:?}"
    );
    let unknown = harness
        .bindings
        .detach_conversation("no-such-channel", "dm:42", HOLDER)
        .await;
    assert_eq!(
        refusal(&unknown),
        Some(Refusal::ChannelNotFound),
        "{unknown:?}"
    );
    // Detach is a live check: an ended holder cannot detach.
    harness.set_status(HOLDER, "expired");
    let ended = harness
        .bindings
        .detach_conversation(CHANNEL, "dm:42", HOLDER)
        .await;
    assert_eq!(
        refusal(&ended),
        Some(Refusal::NotAttachedToSession),
        "{ended:?}"
    );
    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "dm:42"),
        Some(HOLDER)
    );
}

/// The holder check is live: another session can take a conversation whose holder has ended.
#[tokio::test]
async fn another_session_takes_over_an_ended_holder() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(OTHER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;
    let attach_calls = harness.calls().len();
    harness.set_status(HOLDER, "expired");

    harness.attach("dm:42", OTHER).await;

    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "dm:42"),
        Some(OTHER)
    );
    assert_eq!(harness.live("dm:42").await, Some(OTHER));
    assert_eq!(
        harness.calls()[attach_calls..],
        [set_target("dm:42", Some(OTHER), &[OTHER])]
    );
    assert_eq!(
        harness.stored_targets(),
        json!({"dm:42": OTHER.to_string()})
    );
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([("dm:42".to_owned(), OTHER, true)])
    );
}

/// Attach, switch, detach and re-attach on one conversation, then the holder ends.
#[tokio::test]
async fn attach_switch_detach_reattach_sequence() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(LANE, PROJECT_ID));

    harness.attach("dm:99", HOLDER).await;
    assert_eq!(harness.live("dm:99").await, Some(HOLDER));
    let switched = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, "dm:99", LANE)
        .await;
    assert!(switched.is_ok(), "{switched:?}");
    assert_eq!(harness.live("dm:99").await, Some(LANE));
    let detached = harness
        .bindings
        .detach_conversation(CHANNEL, "dm:99", LANE)
        .await;
    assert!(detached.is_ok(), "{detached:?}");
    assert_eq!(harness.live("dm:99").await, None);
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "dm:99"), None);

    harness.attach("dm:99", HOLDER).await;
    assert_eq!(harness.live("dm:99").await, Some(HOLDER));
    harness.set_status(HOLDER, "expired");
    assert_eq!(harness.live("dm:99").await, None);
    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "dm:99"),
        Some(HOLDER)
    );
}

#[tokio::test]
async fn a_session_holds_one_conversation() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("dm:1", HOLDER).await;

    let second = harness
        .bindings
        .attach_conversation(CHANNEL, "dm:2", HOLDER)
        .await;
    assert_eq!(
        refusal(&second),
        Some(Refusal::SessionAttachedElsewhere),
        "{second:?}"
    );

    let idempotent = harness
        .bindings
        .attach_conversation(CHANNEL, "dm:1", HOLDER)
        .await;
    assert!(
        idempotent.is_ok(),
        "re-attaching the same conversation: {idempotent:?}"
    );
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([("dm:1".to_owned(), HOLDER, true)])
    );
}

#[tokio::test]
async fn failed_switch_restores_the_previous_holder() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(LANE, PROJECT_ID));
    harness.attach("dm:99", HOLDER).await;
    let attach_calls = harness.calls().len();
    harness.world().fail_target_writes = true;

    let managed = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, "dm:99", LANE)
        .await;
    assert!(
        matches!(managed, Err(BindingError::Store(_))),
        "{managed:?}"
    );
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([("dm:99".to_owned(), HOLDER, true)])
    );
    assert_eq!(
        harness.calls()[attach_calls..],
        [set_target("dm:99", Some(LANE), &[LANE, HOLDER])],
        "the failed write is the switch's only call: no holder is cancelled"
    );

    // A switch onto an unheld conversation that fails leaves no holder and no managed flag.
    let fresh = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, "topic:5:6", LANE)
        .await;
    assert!(matches!(fresh, Err(BindingError::Store(_))), "{fresh:?}");
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "topic:5:6"), None);
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([("dm:99".to_owned(), HOLDER, true)])
    );
}

#[tokio::test]
async fn remove_if_held_removes_only_the_named_holder() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("group:42", HOLDER).await;

    assert!(
        !harness
            .bindings
            .remove_if_held(CHANNEL_ID, "group:42", OTHER)
    );
    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "group:42"),
        Some(HOLDER)
    );
    assert!(
        harness
            .bindings
            .remove_if_held(CHANNEL_ID, "group:42", HOLDER)
    );
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "group:42"), None);
    assert!(
        !harness
            .bindings
            .remove_if_held(CHANNEL_ID, "group:42", HOLDER)
    );
    // A group target is never persisted, so the raw removal has nothing durable to touch.
    assert_eq!(harness.stored_targets(), Value::Null);
}

#[tokio::test]
async fn attach_requires_an_active_telegram_channel() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    // Stored but not loaded: attach and switch read the loaded channels.
    harness.world().active.clear();

    let attach = harness
        .bindings
        .attach_conversation(CHANNEL, "dm:42", HOLDER)
        .await;
    assert_eq!(
        refusal(&attach),
        Some(Refusal::TelegramChannelRequired),
        "{attach:?}"
    );
    let switch = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, "dm:42", HOLDER)
        .await;
    assert_eq!(
        refusal(&switch),
        Some(Refusal::TelegramChannelRequired),
        "{switch:?}"
    );
    let unknown = harness
        .bindings
        .switch_conversation("no-such-channel", CHANNEL_ID, "dm:42", HOLDER)
        .await;
    assert_eq!(
        refusal(&unknown),
        Some(Refusal::ChannelNotFound),
        "{unknown:?}"
    );

    let mut slack = telegram_channel();
    slack.channel_type = "slack".to_owned();
    harness.world().active.push(slack);
    let non_telegram = harness
        .bindings
        .attach_conversation(CHANNEL, "dm:42", HOLDER)
        .await;
    assert_eq!(
        refusal(&non_telegram),
        Some(Refusal::TelegramChannelRequired),
        "{non_telegram:?}"
    );
    assert_eq!(harness.calls(), Vec::<Call>::new());
}

#[tokio::test]
async fn cancel_failure_rolls_back_managed_target_mutations() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(BindingSession {
        transcript_path: Some(TRANSCRIPT.to_owned()),
        ..session(HOLDER, PROJECT_ID)
    });
    harness
        .world()
        .transcript_sizes
        .insert(TRANSCRIPT.to_owned(), 1234);
    harness.world().fail_cancels = true;
    let before = harness.stored_targets();

    let managed = harness
        .bindings
        .attach_conversation(CHANNEL, "dm:42", HOLDER)
        .await;
    assert!(
        matches!(managed, Err(BindingError::Store(_))),
        "{managed:?}"
    );
    assert_eq!(harness.live("dm:42").await, None);
    assert_eq!(harness.stored_targets(), before);
    assert_eq!(harness.start_offset(HOLDER), None);
    assert_eq!(
        harness.calls(),
        vec![set_target("dm:42", Some(HOLDER), &[HOLDER])]
    );

    // An unmanaged attach writes nothing durable, so its cancel failure still refuses.
    harness.add_session(session(OTHER, PROJECT_ID));
    let unmanaged = harness
        .bindings
        .attach_conversation(CHANNEL, "group:7", OTHER)
        .await;
    assert!(
        matches!(unmanaged, Err(BindingError::Store(_))),
        "{unmanaged:?}"
    );
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "group:7"), None);
    assert!(raw_keys(&harness.bindings).is_empty());

    harness.world().fail_cancels = false;
    harness.attach("dm:42", HOLDER).await;
    harness.world().fail_cancels = true;
    harness.add_session(session(LANE, PROJECT_ID));
    let switched = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, "dm:42", LANE)
        .await;
    assert!(
        matches!(switched, Err(BindingError::Store(_))),
        "{switched:?}"
    );
    assert_eq!(harness.live("dm:42").await, Some(HOLDER));
    assert_eq!(
        harness.stored_targets(),
        json!({"dm:42": HOLDER.to_string()})
    );
    let calls = harness.calls();
    assert!(
        calls.ends_with(&[set_target("dm:42", Some(LANE), &[LANE, HOLDER])]),
        "{calls:?}"
    );
}

/// A guard, green before and after the fix: a clear whose durable write fails keeps the
/// binding where it was, managed flag and listing position included.
#[tokio::test]
async fn failed_clear_write_puts_the_binding_back() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.add_session(session(OTHER, PROJECT_ID));
    for (conversation_id, holder) in [("dm:42", HOLDER), ("group:7", OTHER)] {
        let attached = harness
            .bindings
            .attach_conversation(CHANNEL, conversation_id, holder)
            .await;
        assert!(attached.is_ok(), "{conversation_id}: {attached:?}");
    }
    harness.world().fail_target_writes = true;

    let detached = harness
        .bindings
        .detach_conversation(CHANNEL, "dm:42", HOLDER)
        .await;
    assert!(
        matches!(detached, Err(BindingError::Store(_))),
        "{detached:?}"
    );
    assert_eq!(harness.live("dm:42").await, Some(HOLDER));
    assert_eq!(
        harness.stored_targets(),
        json!({"dm:42": HOLDER.to_string()})
    );
    let order: Vec<_> = harness
        .bindings
        .raw_bindings()
        .into_iter()
        .map(|binding| (binding.conversation_id, binding.session_id, binding.managed))
        .collect();
    assert_eq!(
        order,
        [
            ("dm:42".to_owned(), HOLDER, true),
            ("group:7".to_owned(), OTHER, false)
        ]
    );
}

/// How long a dropped attach's owner gets to finish once its gate opens.
const WAIT: Duration = Duration::from_secs(5);

/// A managed `dm:42` attach by HOLDER, with a recorded transcript length, held at `gate`.
fn gated_attach(gate: &Arc<Gate>, at_cancel: bool) -> Harness {
    let harness = Harness::new(telegram_channel());
    harness.add_session(BindingSession {
        transcript_path: Some(TRANSCRIPT.to_owned()),
        ..session(HOLDER, PROJECT_ID)
    });
    let mut world = harness.world();
    world.transcript_sizes.insert(TRANSCRIPT.to_owned(), 1234);
    let slot = if at_cancel {
        &mut world.cancel_gate
    } else {
        &mut world.target_gate
    };
    *slot = Some(Arc::clone(gate));
    drop(world);
    harness
}

/// Drops the attach once it waits at `gate`, opens the gate, then gives whatever owns the
/// rest of the commit up to WAIT to finish. Every observable must then agree.
async fn drop_at_gate_then_check(harness: &Harness, gate: &Gate) {
    let attach = harness
        .bindings
        .attach_conversation(CHANNEL, "dm:42", HOLDER);
    tokio::select! {
        biased;
        result = attach => panic!("the attach finished past its gate: {result:?}"),
        () = gate.entered.notified() => {}
    }
    gate.release.notify_one();
    let settled = tokio::time::timeout(WAIT, async {
        while harness.live("dm:42").await != Some(HOLDER) {
            tokio::task::yield_now().await;
        }
    })
    .await;

    assert_eq!(
        harness.live("dm:42").await,
        Some(HOLDER),
        "the stored target landed, so the dropped attach's holder must too ({settled:?})"
    );
    assert_eq!(
        harness.stored_targets(),
        json!({"dm:42": HOLDER.to_string()})
    );
    assert_eq!(
        raw_keys(&harness.bindings),
        BTreeSet::from([("dm:42".to_owned(), HOLDER, true)])
    );
    assert_eq!(harness.start_offset(HOLDER), Some(1234));
    assert_eq!(
        harness.calls(),
        vec![set_target("dm:42", Some(HOLDER), &[HOLDER])]
    );
}

/// A caller dropped while its committed target write is still being awaited: the holder,
/// managed flag and offset still publish after the durable queue retirement.
#[tokio::test]
async fn dropped_attach_during_its_target_write_still_publishes() {
    let gate = Arc::new(Gate::default());
    let harness = gated_attach(&gate, false);
    drop_at_gate_then_check(&harness, &gate).await;
}

/// A caller dropped during the durable queue cancellation still gets a complete commit
/// before the holder, managed flag and offset are published.
#[tokio::test]
async fn dropped_attach_during_its_cancel_still_publishes() {
    let gate = Arc::new(Gate::default());
    let harness = gated_attach(&gate, true);
    drop_at_gate_then_check(&harness, &gate).await;
}

/// A clear dropped while its durable write is still pending, then a restore from the row
/// read before that clear: the restore waits until the clear resolves and installs nothing,
/// so memory and the stored target agree that the conversation is free.
#[tokio::test]
async fn restore_during_a_dropped_clear_installs_no_cleared_holder() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;
    let before_clear = harness.stored_channel();
    let gate = Arc::new(Gate::default());
    harness.world().target_gate = Some(Arc::clone(&gate));

    let clear = harness
        .bindings
        .clear_conversation_target(CHANNEL, "dm:42", HOLDER);
    tokio::select! {
        biased;
        result = clear => panic!("the clear finished past its gate: {result:?}"),
        () = gate.entered.notified() => {}
    }
    let mut restore = std::pin::pin!(harness.bindings.restore_telegram_targets(&before_clear));
    let early = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(restore.as_mut(), cx))
    })
    .await;
    assert!(
        early.is_pending(),
        "the restore ran while the dropped clear was unresolved: {early:?}"
    );
    gate.release.notify_one();
    let restored = tokio::time::timeout(WAIT, restore).await;

    assert!(
        restored.is_ok(),
        "the restore did not finish once the clear resolved"
    );
    assert_eq!(harness.stored_targets(), json!({}));
    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "dm:42"),
        None,
        "the clear committed, so the restore must not reinstall its holder"
    );
    assert!(harness.bindings.raw_bindings().is_empty());
}

#[tokio::test]
async fn new_holder_records_mirror_offset_and_cancels_once() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(BindingSession {
        transcript_path: Some(TRANSCRIPT.to_owned()),
        ..session(HOLDER, PROJECT_ID)
    });
    harness
        .world()
        .transcript_sizes
        .insert(TRANSCRIPT.to_owned(), 1234);

    harness.attach("dm:42", HOLDER).await;
    assert_eq!(harness.start_offset(HOLDER), Some(1234));
    assert_eq!(
        harness.calls(),
        vec![set_target("dm:42", Some(HOLDER), &[HOLDER])]
    );

    // Re-attaching the same holder keeps its offset and cancels nothing more.
    harness
        .world()
        .transcript_sizes
        .insert(TRANSCRIPT.to_owned(), 9999);
    harness.attach("dm:42", HOLDER).await;
    assert_eq!(harness.start_offset(HOLDER), Some(1234));
    assert_eq!(
        harness.calls(),
        vec![
            set_target("dm:42", Some(HOLDER), &[HOLDER]),
            set_target("dm:42", Some(HOLDER), &[]),
        ]
    );
    assert_eq!(harness.start_offset(OTHER), None);
}

#[tokio::test]
async fn list_names_the_channel_and_skips_a_missing_row() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.attach("dm:42", HOLDER).await;

    let listed = harness
        .bindings
        .list_conversation_attachments()
        .await
        .expect("the list answers");
    assert_eq!(
        listed,
        vec![ConversationAttachment {
            channel: CHANNEL.to_owned(),
            conversation_id: "dm:42".to_owned(),
            session_id: HOLDER,
        }]
    );

    harness.world().stored.clear();
    let without_row = harness
        .bindings
        .list_conversation_attachments()
        .await
        .expect("the list answers");
    assert_eq!(without_row, Vec::<ConversationAttachment>::new());
}

// The MCP tools.

const SERVER: &str = "gobby-communications";

fn registry(harness: &Harness) -> ToolRegistry {
    ToolRegistry::new(vec![Box::new(AttachmentTools::new(Arc::clone(
        &harness.bindings,
    )))])
    .expect("the binding tools register")
}

fn caller(session_id: Option<&str>, project: Uuid) -> ToolContext {
    ToolContext {
        session_id: session_id.map(str::to_owned),
        project_id: session_id.map(|_| project.to_string()),
        caller: session_id.map(|session| ToolCaller::Session {
            session_id: session.to_owned(),
            user_id: Some("attachment-fixture-owner".to_owned()),
            project_id: project.to_string(),
        }),
        ..ToolContext::default()
    }
}

async fn call(
    registry: &ToolRegistry,
    tool: &str,
    context: ToolContext,
    arguments: Value,
) -> Value {
    registry
        .call(SERVER, tool, context, arguments)
        .await
        .unwrap_or_else(|error| panic!("{tool} failed: {error:?}"))
}

fn recorded(case: &str) -> Value {
    let case: Value = serde_json::from_str(case).expect("a recorded case");
    case
}

/// The three tools carry Python's descriptions, parameters and read-only flags, and the empty
/// list answers as recorded.
#[tokio::test]
async fn descriptors_and_recorded_empty_list_match_python() {
    let harness = Harness::new(telegram_channel());
    let registry = registry(&harness);
    let expected = [
        (
            "list_conversation_attachments",
            "List live attached sessions and their channels/conversations; these sessions \
             reply directly and need no relay.",
            true,
            &[] as &[&str],
        ),
        (
            "attach_conversation",
            "Attach the calling live session to one Telegram conversation. Use \
             dm:<chat_id>, group:<chat_id>, or topic:<chat_id>:<thread_id>.",
            false,
            &["channel", "conversation_id"][..],
        ),
        (
            "detach_conversation",
            "Detach the calling session from a Telegram conversation.",
            false,
            &["channel", "conversation_id"][..],
        ),
    ];
    for (name, description, read_only, properties) in expected {
        let tool = registry
            .tool(SERVER, name)
            .unwrap_or_else(|| panic!("the native {name}"));
        assert_eq!(tool.description(), description, "{name}");
        assert_eq!(tool.read_only(), read_only, "{name}");
        let schema = tool.input_schema();
        let listed: BTreeSet<String> = schema["properties"]
            .as_object()
            .map(|fields| fields.keys().cloned().collect())
            .unwrap_or_default();
        let wanted: BTreeSet<String> = properties.iter().map(|&key| key.to_owned()).collect();
        assert_eq!(listed, wanted, "{name}: no session parameter");
        let required: BTreeSet<String> = schema["required"]
            .as_array()
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(required, wanted, "{name}");
    }

    let list = recorded(LIST_RECORDED);
    let answer = call(
        &registry,
        "list_conversation_attachments",
        caller(None, PROJECT_ID),
        list["invocation"]["arguments"].clone(),
    )
    .await;
    assert_eq!(answer, list["response"]["result"]);
}

#[tokio::test]
async fn calls_without_session_context_answer_the_recorded_refusal() {
    let harness = Harness::new(telegram_channel());
    let registry = registry(&harness);
    for (tool, case) in [
        ("attach_conversation", ATTACH_RECORDED),
        ("detach_conversation", DETACH_RECORDED),
    ] {
        let case = recorded(case);
        let answer = call(
            &registry,
            tool,
            caller(None, PROJECT_ID),
            case["invocation"]["arguments"].clone(),
        )
        .await;
        assert_eq!(answer, case["response"], "{tool}");
        assert_eq!(
            answer["error"],
            json!("Calling session context is required"),
            "{tool}"
        );
    }
    assert!(harness.bindings.raw_bindings().is_empty());
}

#[tokio::test]
async fn attach_and_detach_use_caller_session() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    let registry = registry(&harness);
    let holder = HOLDER.to_string();
    let arguments = json!({"channel": CHANNEL, "conversation_id": "dm:42"});

    let attached = call(
        &registry,
        "attach_conversation",
        caller(Some(&holder), PROJECT_ID),
        arguments.clone(),
    )
    .await;
    assert_eq!(
        attached,
        json!({"session_id": holder, "conversation_id": "dm:42"})
    );
    assert_eq!(
        harness.bindings.raw_holder(CHANNEL_ID, "dm:42"),
        Some(HOLDER)
    );

    let listed = call(
        &registry,
        "list_conversation_attachments",
        caller(Some(&holder), PROJECT_ID),
        json!({}),
    )
    .await;
    assert_eq!(
        listed,
        json!({"attachments": [
            {"channel": CHANNEL, "conversation_id": "dm:42", "session_id": holder},
        ]})
    );
    assert_eq!(
        call(
            &registry,
            "list_conversation_attachments",
            caller(None, PROJECT_ID),
            json!({}),
        )
        .await,
        json!({"attachments": []})
    );

    let detached = call(
        &registry,
        "detach_conversation",
        caller(Some(&holder), PROJECT_ID),
        arguments,
    )
    .await;
    assert_eq!(detached, json!({}));
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "dm:42"), None);
    assert_eq!(harness.stored_targets(), json!({}));
}

#[tokio::test]
async fn tool_refusals_carry_python_text() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, FOREIGN_PROJECT_ID));
    let registry = registry(&harness);
    let holder = HOLDER.to_string();
    let arguments = json!({"channel": CHANNEL, "conversation_id": "dm:42"});

    let foreign = call(
        &registry,
        "attach_conversation",
        caller(Some(&holder), FOREIGN_PROJECT_ID),
        arguments.clone(),
    )
    .await;
    assert_eq!(
        foreign,
        json!({
            "success": false,
            "error": "Conversation attachment requires matching channel project ownership",
        })
    );
    let not_attached = call(
        &registry,
        "detach_conversation",
        caller(Some(&holder), FOREIGN_PROJECT_ID),
        arguments.clone(),
    )
    .await;
    assert_eq!(
        not_attached,
        json!({"success": false, "error": "Conversation is not attached to this session"})
    );
    let not_a_session = call(
        &registry,
        "attach_conversation",
        caller(Some("not-a-session-uuid"), FOREIGN_PROJECT_ID),
        arguments,
    )
    .await;
    assert_eq!(
        not_a_session,
        json!({"success": false, "error": "A live non-comms session is required"})
    );
    assert!(harness.bindings.raw_bindings().is_empty());
}

// The store.

async fn arm_target_fixture(db: &hub::Fixture) -> anyhow::Result<()> {
    let deployment = "comms-attachment-store-fixture";
    db.client
        .execute(
            "INSERT INTO deployment_runtime \
             (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'synthetic')",
            &[&deployment],
        )
        .await?;
    db.pool
        .rebind_fence(gobby_core::write_fence::WriteFence::new(deployment, 1));
    Ok(())
}

/// Setting and clearing targets keeps every other configuration key and target, and leaves
/// the map in the shape Python reads: `{"<conversation_id>": "<session uuid text>"}`. Needs
/// the test hub; without one it returns early.
#[tokio::test]
async fn stored_targets_keep_python_shape() -> anyhow::Result<()> {
    let Some(db) = hub::Fixture::open().await? else {
        return Ok(());
    };
    arm_target_fixture(&db).await?;
    db.client
        .execute(
            "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
             VALUES ($1, 'telegram', 'telegram-targets', true, \
                     '{\"bot_token\": \"$secret:telegram-token\"}'::jsonb)",
            &[&CHANNEL_ID],
        )
        .await?;
    let read = || async {
        store::channel_by_name(&db.pool, "telegram-targets")
            .await
            .map(|channel| channel.map(|channel| Value::Object(channel.config_json)))
    };

    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, "dm:99", Some(HOLDER), None, &[])
        .await?;
    assert_eq!(
        read().await?,
        Some(json!({
            "bot_token": "$secret:telegram-token",
            "telegram_agent_targets": {"dm:99": HOLDER.to_string()},
        }))
    );
    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, "topic:5:6", Some(LANE), None, &[])
        .await?;
    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, "dm:99", None, None, &[]).await?;
    assert_eq!(
        read().await?,
        Some(json!({
            "bot_token": "$secret:telegram-token",
            "telegram_agent_targets": {"topic:5:6": LANE.to_string()},
        }))
    );
    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, "topic:5:6", None, None, &[]).await?;
    assert_eq!(
        read().await?,
        Some(json!({
            "bot_token": "$secret:telegram-token",
            "telegram_agent_targets": {},
        }))
    );
    Ok(())
}
// Witness tests for the GREEN carry-ins S1 and S2. Appended verbatim to the end of
// crates/gcomms/tests/attachments.rs only if the coordinator grants it. They reuse that file's
// fixtures (Harness, Fake via `fail_target_writes`, telegram_channel, session, registry,
// caller, call, hub::Fixture, CHANNEL, CHANNEL_ID, HOLDER, PROJECT_ID) and its imports
// (store, StoreError, Value, json). No helper changes are needed; new paths are written in
// full so no `use` line has to move.

/// S1 witness: on the test hub, setting and clearing a target leaves every other
/// configuration key byte-equal, a secret-reference key included, and the conversation id
/// reaches the server as data (a quote and a brace in it are stored as a literal key).
#[tokio::test]
async fn target_writes_leave_other_config_keys_byte_equal() -> anyhow::Result<()> {
    let Some(db) = hub::Fixture::open().await? else {
        return Ok(());
    };
    arm_target_fixture(&db).await?;
    db.client
        .execute(
            "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
             VALUES ($1, 'telegram', 'telegram-witness', true, \
                     '{\"webhook_secret\": \"$secret:x\", \"allow_from\": [\"42\"]}'::jsonb)",
            &[&CHANNEL_ID],
        )
        .await?;
    let read = || async {
        db.client
            .query_one(
                "SELECT (config_json - 'telegram_agent_targets')::text AS others, \
                        config_json->'telegram_agent_targets' AS targets \
                 FROM comms_channels WHERE id = $1",
                &[&CHANNEL_ID],
            )
            .await
            .map(|row| {
                (
                    row.get::<_, String>("others"),
                    row.get::<_, Option<Value>>("targets"),
                )
            })
    };
    let (before, targets) = read().await?;
    assert_eq!(targets, None);

    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, "dm:42", Some(HOLDER), None, &[])
        .await?;
    let (after_set, targets) = read().await?;
    assert_eq!(after_set, before, "set leaves the other keys byte-equal");
    assert_eq!(targets, Some(json!({"dm:42": HOLDER.to_string()})));

    let hostile = "dm:1'}, \"webhook_secret\": \"x";
    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, hostile, Some(HOLDER), None, &[])
        .await?;
    let (after_hostile, targets) = read().await?;
    assert_eq!(after_hostile, before, "a quoted key is data, not SQL");
    assert_eq!(
        targets,
        Some(json!({"dm:42": HOLDER.to_string(), hostile: HOLDER.to_string()}))
    );
    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, hostile, None, None, &[]).await?;

    store::set_telegram_agent_target(&db.pool, CHANNEL_ID, "dm:42", None, None, &[]).await?;
    let (after_clear, targets) = read().await?;
    assert_eq!(
        after_clear, before,
        "clear leaves the other keys byte-equal"
    );
    assert_eq!(
        targets,
        Some(json!({})),
        "the last removal keeps an empty map"
    );
    Ok(())
}

/// S2 witness: a store failure under a tool answers the fixed text, never the store error's
/// own text, and leaves no holder.
#[tokio::test]
async fn tool_store_failure_answers_fixed_text() {
    let harness = Harness::new(telegram_channel());
    harness.add_session(session(HOLDER, PROJECT_ID));
    harness.world().fail_target_writes = true;
    let registry = registry(&harness);
    let holder = HOLDER.to_string();

    let answer = call(
        &registry,
        "attach_conversation",
        caller(Some(&holder), PROJECT_ID),
        json!({"channel": CHANNEL, "conversation_id": "dm:42"}),
    )
    .await;

    assert_eq!(
        answer,
        json!({"success": false, "error": "Conversation binding storage is unavailable"})
    );
    assert_eq!(
        answer["error"],
        json!(gobby_comms::attachments::tools::STORE_UNAVAILABLE)
    );
    let store_text = StoreError::Direction.to_string();
    assert!(
        !answer.to_string().contains(&store_text),
        "the store error's text never reaches the caller"
    );
    assert_eq!(harness.bindings.raw_holder(CHANNEL_ID, "dm:42"), None);
}
