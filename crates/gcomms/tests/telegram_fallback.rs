//! Private Telegram targets are rebound, kept or cleared when their session ends, as
//! `src/gobby/communications/telegram_fallback.py` does.
//!
//! The session store, operator routing, channel store, sender and the bindings' communications
//! calls are one in-memory fake with one ordered call log. The holders are set up through the
//! real [`ConversationBindings`] API (`attach_conversation`, `restore_telegram_targets`), so
//! every test reads the real binding state. The fake's session record serves both views: the
//! fallback's [`FallbackSession`] and the bindings' [`BindingSession`].
//!
//! | Native test | `telegram_fallback.py` lines |
//! |---|---|
//! | `live_session_at_transition_is_left_alone_until_it_ends` | 65-68, then 111-139 |
//! | `group_holder_of_ended_session_is_dropped_without_notice` | 111-125 (the raw pop, and the early return when nothing is attached) |
//! | `dm_holder_rebinds_to_first_candidate_same_project_first` | 127-139, 146-162 |
//! | `ineligible_candidates_are_skipped` | 132-134 |
//! | `resumable_session_keeps_managed_targets_but_drops_group_holders` | 69-74, 111-125 |
//! | `object_clear_attempt_ends_resumability_other_values_keep_it` | 76-84 |
//! | `native_clear_successor_is_tried_before_candidates` | 85-110, 139 |
//! | `only_an_expired_terminal_session_without_a_run_is_resumable` | 65-75 (status, type, run, and a missing session) |
//! | `native_clear_successor_skips_the_auto_attach_check` | 132-139 (only candidates are filtered) |
//! | `successors_without_a_live_one_end_resumability` | 101-110 |
//! | `child_differing_in_one_lineage_field_is_not_a_successor` | 91-100 |
//! | `refused_candidate_moves_to_the_next` | 146-158 |
//! | `all_candidates_refused_clears_and_sends_choose_notice` | 166-188 |
//! | `no_candidates_sends_none_running_notice` | 183-187 (a refused successor is not a candidate) |
//! | `topic_notice_carries_thread_id` | 176-182 |
//! | `non_telegram_or_missing_channel_skips_conversation` | 142-144 |
//! | `switch_if_held_refuses_a_changed_or_resumed_holder` | 22-36 |
//! | `clear_if_ended_waits_for_the_holder_to_end` | 39-49 |
//! | `channel_error_on_one_conversation_still_processes_the_next` | 140-141, 189-190 |
//! | `lookup_errors_before_the_rebind_loop_stop_the_run` | 56-59, 65-131 |
//! | `failed_replacement_commit_keeps_previous_holder` | native-only, `switch_conversation`'s rollback as 35 reaches it |
//! | `store_error_on_a_replacement_abandons_the_conversation` | 150-158, 189-190 (only `ValueError` tries the next candidate) |
//! | `no_notice_when_the_holder_changed_before_the_clear` | 166-175 |
//! | `remove_if_held_refuses_dm_and_managed_keys` | native-only, the disjointness of the raw pop (120-123) and the gated switch |

use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use gobby_comms::attachments::{
    BindingComms, BindingError, BindingSession, ConversationBindings, TELEGRAM_AGENT_TARGETS,
};
use gobby_comms::inbound::OperatorSessions;
use gobby_comms::inbound::OperatorTarget::{self, Live, Nobody, Offline};
use gobby_comms::model::ChannelConfig;
use gobby_comms::send::SendError;
use gobby_comms::store::StoreError;
use gobby_comms::telegram_fallback::{
    FallbackComms, FallbackSession, LIVE_SESSION_LIMIT, NO_ELIGIBLE_AVAILABLE_NOTICE,
    NO_ELIGIBLE_RUNNING_NOTICE, SessionEnded, fallback_telegram_targets,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const CHANNEL_ID: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_000000000001);
const CHANNEL: &str = "telegram-main";
const SECOND_CHANNEL_ID: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_000000000002);
const SECOND_CHANNEL: &str = "telegram-alt";
/// The channel's operator project, and the ended session's project.
const PROJECT_ID: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000a1);
const OTHER_PROJECT_ID: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000a2);
/// The session whose end the fallback handles.
const ENDED: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000e0);
const OTHER: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000e1);
const CANDIDATE: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000c0);
const SECOND_CANDIDATE: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000c1);
const THIRD_CANDIDATE: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000c2);
const FOURTH_CANDIDATE: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000c3);
const SUCCESSOR: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000d0);
const SECOND_SUCCESSOR: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000d1);
const THIRD_SUCCESSOR: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000d2);
const SPAWNED_CHILD: Uuid = Uuid::from_u128(0xfa11bac0_0000_4000_8000_0000000000d3);

const DM: &str = "dm:42";
const GROUP: &str = "group:-100";
const TOPIC: &str = "topic:-100:9";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One call the fallback or the bindings made, in order. Session lookups the bindings make
/// are not recorded; the fallback's are.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Session(Uuid),
    Children(Uuid),
    LiveSessions(usize),
    LiveProjectSessions(Uuid, usize),
    ClearAttempt(Uuid),
    Channel(Uuid),
    SetTarget {
        channel_id: Uuid,
        conversation_id: String,
        session_id: Option<Uuid>,
        retire_sessions: Vec<Uuid>,
    },
    Cancel(Uuid),
    Send {
        channel: String,
        content: String,
        metadata: Value,
    },
}

/// A call kind the fake can fail. Each failing call is recorded before it fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Fail {
    Session,
    ClearAttempt,
    Children,
    LiveSessions,
    TargetWrites,
    /// The bindings' own reads, which leave no [`Call`].
    BindingSession,
    BindingChannel,
}

/// Runs inside the fallback's channel lookup, outside the bindings' gate.
type Hook = Box<dyn FnOnce() -> BoxFut<'static, ()> + Send>;

#[derive(Default)]
struct World {
    /// Stored and active channels alike.
    channels: Vec<ChannelConfig>,
    sessions: HashMap<Uuid, FallbackSession>,
    /// Children by parent, `created_at` ascending.
    children: HashMap<Uuid, Vec<Uuid>>,
    /// The live list, in the store's `updated_at DESC, id DESC` order.
    live: Vec<Uuid>,
    ineligible: HashSet<Uuid>,
    clear_attempts: HashMap<Uuid, Value>,
    failing: HashSet<Fail>,
    failing_channels: HashSet<Uuid>,
    channel_hook: Option<Hook>,
    project_list_hook: Option<Hook>,
    clear_attempt_hook: Option<Hook>,
    calls: Vec<Call>,
}

struct Fake {
    world: Mutex<World>,
}

impl Fake {
    fn record(&self, call: Call, fail: Fail) -> Result<(), StoreError> {
        let mut world = lock(&self.world);
        world.calls.push(call);
        if world.failing.contains(&fail) {
            return Err(StoreError::Direction);
        }
        Ok(())
    }

    fn binding_read(&self, fail: Fail) -> Result<(), StoreError> {
        if lock(&self.world).failing.contains(&fail) {
            return Err(StoreError::Direction);
        }
        Ok(())
    }

    fn channel_named(&self, name: &str) -> Option<ChannelConfig> {
        lock(&self.world)
            .channels
            .iter()
            .find(|channel| channel.name == name)
            .cloned()
    }

    fn channel_with_id(&self, channel_id: Uuid) -> Option<ChannelConfig> {
        lock(&self.world)
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .cloned()
    }

    fn sessions_of(&self, ids: &[Uuid]) -> Vec<FallbackSession> {
        let world = lock(&self.world);
        ids.iter()
            .filter_map(|id| world.sessions.get(id).cloned())
            .collect()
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
        Box::pin(async move { Ok(self.channel_named(name)) })
    }

    fn stored_channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move { Ok(self.channel_named(name)) })
    }

    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            self.binding_read(Fail::BindingChannel)?;
            Ok(self.channel_with_id(channel_id))
        })
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>> {
        Box::pin(async move {
            self.binding_read(Fail::BindingSession)?;
            let found = lock(&self.world)
                .sessions
                .get(&session_id)
                .map(|session| BindingSession {
                    id: session.id,
                    status: session.status.clone(),
                    source: session.source.clone(),
                    session_type: session.session_type.clone(),
                    project_id: session.project_id,
                    transcript_path: None,
                });
            Ok(found)
        })
    }

    fn set_telegram_agent_target<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
        retire_sessions: &'a [Uuid],
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let call = Call::SetTarget {
                channel_id,
                conversation_id: conversation_id.to_owned(),
                session_id,
                retire_sessions: retire_sessions.to_vec(),
            };
            self.record(call, Fail::TargetWrites)?;
            let mut world = lock(&self.world);
            for channel in &mut world.channels {
                if channel.id == channel_id {
                    apply_target(channel, conversation_id, session_id);
                }
            }
            Ok(())
        })
    }

    fn cancel_transcript_messages(&self, session_id: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move {
            lock(&self.world).calls.push(Call::Cancel(session_id));
            Ok(())
        })
    }

    fn transcript_offset<'a>(&'a self, _transcript_path: &'a str) -> BoxFut<'a, u64> {
        Box::pin(async { 0 })
    }
}

impl FallbackComms for Fake {
    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<FallbackSession>, StoreError>> {
        Box::pin(async move {
            self.record(Call::Session(session_id), Fail::Session)?;
            Ok(lock(&self.world).sessions.get(&session_id).cloned())
        })
    }

    fn children(&self, parent_id: Uuid) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(async move {
            self.record(Call::Children(parent_id), Fail::Children)?;
            let ids = lock(&self.world)
                .children
                .get(&parent_id)
                .cloned()
                .unwrap_or_default();
            Ok(self.sessions_of(&ids))
        })
    }

    fn live_sessions(&self, limit: usize) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(async move {
            self.record(Call::LiveSessions(limit), Fail::LiveSessions)?;
            let ids = lock(&self.world).live.clone();
            Ok(self.sessions_of(&ids))
        })
    }

    fn clear_attempt(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Value>, StoreError>> {
        Box::pin(async move {
            self.record(Call::ClearAttempt(session_id), Fail::ClearAttempt)?;
            let hook = lock(&self.world).clear_attempt_hook.take();
            if let Some(hook) = hook {
                hook().await;
            }
            Ok(lock(&self.world).clear_attempts.get(&session_id).cloned())
        })
    }

    fn can_auto_attach<'a>(
        &'a self,
        session: &'a FallbackSession,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move { Ok(!lock(&self.world).ineligible.contains(&session.id)) })
    }

    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let hook = {
                let mut world = lock(&self.world);
                world.calls.push(Call::Channel(channel_id));
                world.channel_hook.take()
            };
            if let Some(hook) = hook {
                hook().await;
            }
            if lock(&self.world).failing_channels.contains(&channel_id) {
                return Err(StoreError::Direction);
            }
            Ok(self.channel_with_id(channel_id))
        })
    }

    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), SendError>> {
        Box::pin(async move {
            lock(&self.world).calls.push(Call::Send {
                channel: channel_name.to_owned(),
                content: content.to_owned(),
                metadata: Value::Object(metadata),
            });
            Ok(())
        })
    }
}

impl OperatorSessions for Fake {
    fn live_project_sessions(
        &self,
        project_id: Uuid,
        limit: usize,
    ) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(async move {
            self.record(
                Call::LiveProjectSessions(project_id, limit),
                Fail::LiveSessions,
            )?;
            let (ids, hook) = {
                let mut world = lock(&self.world);
                (world.live.clone(), world.project_list_hook.take())
            };
            if let Some(hook) = hook {
                hook().await;
            }
            Ok(self
                .sessions_of(&ids)
                .into_iter()
                .filter(|session| session.project_id == Some(project_id))
                .take(limit)
                .collect())
        })
    }
}

/// A Telegram channel whose operator project is [`PROJECT_ID`].
fn telegram_channel(id: Uuid, name: &str) -> ChannelConfig {
    let mut config_json = Map::new();
    config_json.insert(
        "operator_project_id".to_owned(),
        json!(PROJECT_ID.to_string()),
    );
    ChannelConfig {
        id,
        channel_type: "telegram".to_owned(),
        name: name.to_owned(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

/// A live operator-owned terminal session on machine-1. The ended session starts as one, so a
/// session of this shape in the same project is its native-clear successor lineage.
fn live_session(id: Uuid, project_id: Uuid) -> FallbackSession {
    FallbackSession {
        id,
        status: "active".to_owned(),
        session_type: Some("terminal".to_owned()),
        agent_run_id: None,
        agent_depth: 0,
        source: "claude".to_owned(),
        machine_id: Some("machine-1".to_owned()),
        project_id: Some(project_id),
    }
}

fn expired_session(id: Uuid, project_id: Uuid) -> FallbackSession {
    let mut session = live_session(id, project_id);
    "expired".clone_into(&mut session.status);
    session
}

fn send(channel: &str, content: &str, metadata: Value) -> Call {
    Call::Send {
        channel: channel.to_owned(),
        content: content.to_owned(),
        metadata,
    }
}

struct Harness {
    fake: Arc<Fake>,
    bindings: Arc<ConversationBindings>,
}

impl Harness {
    /// One Telegram channel, and [`ENDED`] live in [`PROJECT_ID`].
    fn new() -> Self {
        let world = World {
            channels: vec![telegram_channel(CHANNEL_ID, CHANNEL)],
            ..World::default()
        };
        let fake = Arc::new(Fake {
            world: Mutex::new(world),
        });
        let comms: Arc<dyn BindingComms> = fake.clone();
        let harness = Self {
            fake,
            bindings: Arc::new(ConversationBindings::new(comms)),
        };
        harness.add(live_session(ENDED, PROJECT_ID));
        harness
    }

    fn world(&self) -> MutexGuard<'_, World> {
        lock(&self.fake.world)
    }

    fn add(&self, session: FallbackSession) {
        self.world().sessions.insert(session.id, session);
    }

    fn set_live(&self, ids: &[Uuid]) {
        self.world().live = ids.to_vec();
    }

    /// Ends [`ENDED`]: expired, and not resumable unless `resumable` (a spawned run is never).
    fn end(&self, resumable: bool) {
        let mut world = self.world();
        let session = world.sessions.get_mut(&ENDED).expect("the ended session");
        "expired".clone_into(&mut session.status);
        if !resumable {
            session.agent_run_id = Some("run-ended".to_owned());
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.world().calls.clone()
    }

    fn clear_calls(&self) {
        self.world().calls.clear();
    }

    fn called(&self, call: &Call) -> bool {
        self.world().calls.contains(call)
    }

    fn sends(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| matches!(call, Call::Send { .. }))
            .collect()
    }

    fn writes(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| matches!(call, Call::SetTarget { .. } | Call::Cancel(_)))
            .collect()
    }

    fn channel(&self) -> ChannelConfig {
        self.fake.channel_with_id(CHANNEL_ID).expect("the channel")
    }

    fn targets(&self) -> Value {
        self.channel()
            .config_json
            .get(TELEGRAM_AGENT_TARGETS)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn holder(&self, conversation_id: &str) -> Option<Uuid> {
        self.bindings.raw_holder(CHANNEL_ID, conversation_id)
    }

    async fn attach(&self, conversation_id: &str, session_id: Uuid) {
        let result = self
            .bindings
            .attach_conversation(CHANNEL, conversation_id, session_id)
            .await;
        assert!(result.is_ok(), "attach {conversation_id}: {result:?}");
    }

    /// Persists `targets` on the channel and restores them as managed holders, unchecked.
    async fn restore(&self, channel_id: Uuid, targets: &[(&str, Uuid)]) {
        let channel = {
            let mut world = self.world();
            let channel = world
                .channels
                .iter_mut()
                .find(|channel| channel.id == channel_id)
                .expect("the channel");
            let map: Map<String, Value> = targets
                .iter()
                .map(|(conversation_id, session_id)| {
                    ((*conversation_id).to_owned(), json!(session_id.to_string()))
                })
                .collect();
            channel
                .config_json
                .insert(TELEGRAM_AGENT_TARGETS.to_owned(), Value::Object(map));
            channel.clone()
        };
        let restored = self.bindings.restore_telegram_targets(&channel).await;
        assert!(!restored.is_empty(), "restore installed nothing");
    }

    async fn run(&self) {
        let ended = SessionEnded {
            session_id: ENDED,
            project_id: Some(PROJECT_ID),
        };
        fallback_telegram_targets(&self.bindings, &*self.fake, &ended).await;
    }
}

/// [`ENDED`] holds [`DM`] through attach and has ended, not resumable.
async fn dm_held_by_ended() -> Harness {
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.end(false);
    harness
}

/// [`ENDED`] holds [`GROUP`] (attached while live) and the managed [`DM`] and [`TOPIC`]
/// (restored), and has ended; resumable when `resumable`.
async fn group_and_managed_held_by_ended(resumable: bool) -> Harness {
    let harness = Harness::new();
    harness.attach(GROUP, ENDED).await;
    harness
        .restore(CHANNEL_ID, &[(DM, ENDED), (TOPIC, ENDED)])
        .await;
    harness.end(resumable);
    harness
}

#[tokio::test]
async fn operator_reconcile_keeps_live_terminal_holder_without_listing_candidates() {
    let h = Harness::new();
    h.attach(DM, ENDED).await;
    h.clear_calls();
    assert_eq!(
        h.bindings
            .reconcile_operator(&h.channel(), Some(DM), h.fake.as_ref())
            .await
            .unwrap(),
        Live(ENDED)
    );
    assert!(!h.called(&Call::LiveProjectSessions(PROJECT_ID, LIVE_SESSION_LIMIT)));
    assert!(h.writes().is_empty());
}

#[tokio::test]
async fn operator_reconcile_keeps_holder_that_resumes_during_project_listing() {
    let h = dm_held_by_ended().await;
    h.clear_calls();
    let fake = h.fake.clone();
    h.world().project_list_hook = Some(Box::new(move || {
        Box::pin(async move {
            lock(&fake.world).sessions.get_mut(&ENDED).unwrap().status = "active".into();
        })
    }));
    assert_eq!(
        h.bindings
            .reconcile_operator(&h.channel(), Some(DM), h.fake.as_ref())
            .await
            .unwrap(),
        Live(ENDED)
    );
    assert!(h.called(&Call::LiveProjectSessions(PROJECT_ID, LIVE_SESSION_LIMIT)));
    assert!(h.writes().is_empty());
}

#[tokio::test]
async fn operator_reconcile_clears_stale_holder_and_attaches_first_eligible_candidate() {
    let h = dm_held_by_ended().await;
    h.add(live_session(OTHER, OTHER_PROJECT_ID));
    h.add(live_session(CANDIDATE, PROJECT_ID));
    h.add(live_session(SECOND_CANDIDATE, PROJECT_ID));
    h.add(live_session(THIRD_CANDIDATE, PROJECT_ID));
    h.world().ineligible.insert(CANDIDATE);
    h.set_live(&[OTHER, CANDIDATE, SECOND_CANDIDATE, THIRD_CANDIDATE]);
    h.clear_calls();
    assert_eq!(
        h.bindings
            .reconcile_operator(&h.channel(), Some(DM), h.fake.as_ref())
            .await
            .unwrap(),
        Live(SECOND_CANDIDATE)
    );
    assert_eq!(h.holder(DM), Some(SECOND_CANDIDATE));
    assert!(h.called(&Call::SetTarget {
        channel_id: CHANNEL_ID,
        conversation_id: DM.into(),
        session_id: None,
        retire_sessions: vec![ENDED],
    }));
    assert_eq!(h.targets()[DM], json!(SECOND_CANDIDATE));
}

#[tokio::test]
async fn operator_reconcile_distinguishes_no_conversation_no_candidate_and_store_error() {
    let h = dm_held_by_ended().await;
    h.clear_calls();
    assert_eq!(
        h.bindings
            .reconcile_operator(&h.channel(), None, h.fake.as_ref())
            .await
            .unwrap(),
        Nobody
    );
    assert_eq!(h.holder(DM), Some(ENDED));
    assert!(h.calls().is_empty());
    h.world().failing.insert(Fail::LiveSessions);
    assert!(
        h.bindings
            .reconcile_operator(&h.channel(), Some(DM), h.fake.as_ref())
            .await
            .is_err()
    );
    assert_eq!(h.holder(DM), Some(ENDED));
    h.world().failing.remove(&Fail::LiveSessions);
    assert_eq!(
        h.bindings
            .reconcile_operator(&h.channel(), Some(DM), h.fake.as_ref())
            .await
            .unwrap(),
        Nobody
    );
    assert_eq!(h.holder(DM), None);
    assert!(h.called(&Call::SetTarget {
        channel_id: CHANNEL_ID,
        conversation_id: DM.into(),
        session_id: None,
        retire_sessions: vec![ENDED],
    }));
}

#[tokio::test]
async fn operator_reconcile_holds_binding_gate_across_project_listing() {
    let h = dm_held_by_ended().await;
    h.add(live_session(CANDIDATE, PROJECT_ID));
    h.add(live_session(SECOND_CANDIDATE, PROJECT_ID));
    h.set_live(&[CANDIDATE, SECOND_CANDIDATE]);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (list_entered, finish_list) = (entered.clone(), release.clone());
    h.world().project_list_hook = Some(Box::new(move || {
        Box::pin(async move {
            list_entered.notify_one();
            finish_list.notified().await;
        })
    }));
    let channel = h.channel();
    let mut reconcile = std::pin::pin!(h.bindings.reconcile_operator(
        &channel,
        Some(DM),
        h.fake.as_ref()
    ));
    tokio::select! {
        _ = entered.notified() => {},
        result = &mut reconcile => panic!("reconcile returned before listing candidates: {result:?}"),
    }
    let mut attach = std::pin::pin!(
        h.bindings
            .attach_conversation(CHANNEL, DM, SECOND_CANDIDATE)
    );
    assert!(poll_fn(|cx| Poll::Ready(attach.as_mut().poll(cx).is_pending())).await);
    release.notify_one();
    assert_eq!(reconcile.await.unwrap(), Live(CANDIDATE));
    assert!(attach.await.is_err());
    assert_eq!(h.holder(DM), Some(CANDIDATE));
}

/// [`DM`] is attached to [`ENDED`], which has expired and can resume, while [`CANDIDATE`] is
/// live and eligible.
async fn dm_held_by_resumable() -> Harness {
    let h = Harness::new();
    h.attach(DM, ENDED).await;
    h.end(true);
    h.add(live_session(CANDIDATE, PROJECT_ID));
    h.set_live(&[CANDIDATE]);
    h.clear_calls();
    h
}

impl Harness {
    async fn reconcile(&self, conversation_id: &str) -> Result<OperatorTarget, BindingError> {
        self.bindings
            .reconcile_operator(&self.channel(), Some(conversation_id), self.fake.as_ref())
            .await
    }

    fn resume(&self, project_id: Uuid) {
        self.add(live_session(ENDED, project_id));
    }
}

#[tokio::test]
async fn operator_target_survives_exit_drains_and_resume_without_a_new_attach() {
    let h = dm_held_by_resumable().await;
    let targets = h.targets();
    h.run().await;
    for _ in 0..3 {
        assert_eq!(h.reconcile(DM).await.unwrap(), Offline);
        assert_eq!(h.holder(DM), Some(ENDED));
    }

    h.resume(PROJECT_ID);

    assert_eq!(h.reconcile(DM).await.unwrap(), Live(ENDED));
    assert_eq!(h.targets(), targets);
    assert!(h.writes().is_empty());
}

#[tokio::test]
async fn operator_reconcile_and_status_fallback_agree_on_what_is_resumable() {
    type Shape = fn(&mut World);
    fn ended(world: &mut World) -> &mut FallbackSession {
        world.sessions.get_mut(&ENDED).expect("the ended session")
    }
    let cases: [(&str, Shape, bool); 7] = [
        ("expired terminal", |_| {}, true),
        (
            "archived",
            |world| ended(world).status = "archived".into(),
            false,
        ),
        (
            "headless",
            |world| ended(world).session_type = Some("headless".into()),
            false,
        ),
        (
            "spawned run",
            |world| ended(world).agent_run_id = Some("run-ended".into()),
            false,
        ),
        (
            "clear marker",
            |world| {
                world
                    .clear_attempts
                    .insert(ENDED, json!({"requested": true}));
            },
            false,
        ),
        (
            "clear successor",
            |world| {
                let successor = expired_session(SUCCESSOR, PROJECT_ID);
                world.sessions.insert(SUCCESSOR, successor);
                world.children.insert(ENDED, vec![SUCCESSOR]);
            },
            false,
        ),
        (
            "deleted",
            |world| {
                world.sessions.remove(&ENDED);
            },
            false,
        ),
    ];
    for (label, shape, kept) in cases {
        let expected = if kept { ENDED } else { CANDIDATE };

        let fallback = dm_held_by_resumable().await;
        shape(&mut fallback.world());
        fallback.run().await;
        assert_eq!(fallback.holder(DM), Some(expected), "fallback: {label}");

        let reconcile = dm_held_by_resumable().await;
        shape(&mut reconcile.world());
        let target = reconcile.reconcile(DM).await.unwrap();
        let expected_target = if kept { Offline } else { Live(CANDIDATE) };
        assert_eq!(target, expected_target, "reconcile: {label}");
        assert_eq!(reconcile.holder(DM), Some(expected), "reconcile: {label}");
    }
}

#[tokio::test]
async fn operator_choice_made_while_the_holder_is_offline_is_not_undone_by_its_resume() {
    let h = dm_held_by_resumable().await;
    assert_eq!(h.reconcile(DM).await.unwrap(), Offline);
    h.bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, DM, CANDIDATE)
        .await
        .unwrap();

    h.resume(PROJECT_ID);

    assert_eq!(h.reconcile(DM).await.unwrap(), Live(CANDIDATE));
    assert_eq!(h.targets()[DM], json!(CANDIDATE));
}

#[tokio::test]
async fn operator_reconcile_releases_an_unmanaged_holder_that_could_resume() {
    let h = Harness::new();
    h.attach(GROUP, ENDED).await;
    h.end(true);

    assert_eq!(h.reconcile(GROUP).await.unwrap(), Nobody);
    assert_eq!(h.holder(GROUP), None);
}

#[tokio::test]
async fn operator_reconcile_keeps_the_target_when_the_resumability_lookup_fails() {
    let h = dm_held_by_resumable().await;
    for fail in [
        Fail::Session,
        Fail::ClearAttempt,
        Fail::Children,
        Fail::BindingSession,
        Fail::BindingChannel,
    ] {
        h.world().failing.insert(fail);
        assert!(h.reconcile(DM).await.is_err(), "{fail:?}");
        h.world().failing.remove(&fail);
    }

    assert_eq!(h.reconcile(DM).await.unwrap(), Offline);
    assert_eq!(h.holder(DM), Some(ENDED));
    assert!(h.writes().is_empty());
}

/// A provider may resume a session from another project's directory, which moves its row. The
/// operator could not attach that session, so it must not receive the waiting messages.
#[tokio::test]
async fn holder_that_resumes_in_a_project_the_channel_does_not_own_is_released() {
    let h = dm_held_by_resumable().await;
    assert_eq!(h.reconcile(DM).await.unwrap(), Offline);

    h.resume(OTHER_PROJECT_ID);

    // Without an eligible seat nobody receives the messages, so they stay queued.
    h.set_live(&[]);
    assert_eq!(h.reconcile(DM).await.unwrap(), Nobody);
    assert_eq!(h.holder(DM), None);

    h.set_live(&[CANDIDATE]);
    assert_eq!(h.reconcile(DM).await.unwrap(), Live(CANDIDATE));
}

/// The caller's copy of the channel may be older than the stored one, which decides.
#[tokio::test]
async fn live_holder_is_released_when_the_stored_channel_moved_to_another_project() {
    let h = Harness::new();
    h.attach(DM, ENDED).await;
    h.add(live_session(CANDIDATE, PROJECT_ID));
    h.add(live_session(OTHER, OTHER_PROJECT_ID));
    h.set_live(&[CANDIDATE, OTHER]);
    let stale = h.channel();
    h.world().channels[0].config_json.insert(
        "operator_project_id".to_owned(),
        json!(OTHER_PROJECT_ID.to_string()),
    );

    let target = h
        .bindings
        .reconcile_operator(&stale, Some(DM), h.fake.as_ref())
        .await
        .unwrap();

    assert_eq!(target, Live(OTHER));
    assert_eq!(h.holder(DM), Some(OTHER));
}

/// An offline holder is kept only for a session the stored channel still owns. Otherwise the
/// messages would wait for a session that can never receive them.
#[tokio::test]
async fn offline_resumable_holder_is_released_when_the_stored_channel_moved_to_another_project() {
    let h = dm_held_by_resumable().await;
    h.add(live_session(OTHER, OTHER_PROJECT_ID));
    h.set_live(&[CANDIDATE, OTHER]);
    let stale = h.channel();
    h.world().channels[0].config_json.insert(
        "operator_project_id".to_owned(),
        json!(OTHER_PROJECT_ID.to_string()),
    );

    let target = h
        .bindings
        .reconcile_operator(&stale, Some(DM), h.fake.as_ref())
        .await
        .unwrap();

    assert_eq!(target, Live(OTHER));
    assert_eq!(h.holder(DM), Some(OTHER));
}

#[tokio::test]
async fn offline_resumable_holder_is_kept_when_its_ownership_read_fails() {
    let h = dm_held_by_resumable().await;
    let fake = h.fake.clone();
    // The first read of the holder succeeds; the one after the resumability lookup fails.
    h.world().clear_attempt_hook = Some(Box::new(move || {
        Box::pin(async move {
            lock(&fake.world).failing.insert(Fail::BindingSession);
        })
    }));

    assert!(h.reconcile(DM).await.is_err());
    h.world().failing.remove(&Fail::BindingSession);
    assert_eq!(h.holder(DM), Some(ENDED));
    assert!(h.writes().is_empty());
}

#[tokio::test]
async fn operator_choice_during_the_resumability_lookup_waits_and_then_wins() {
    let h = dm_held_by_resumable().await;
    h.add(live_session(SECOND_CANDIDATE, PROJECT_ID));
    h.world()
        .clear_attempts
        .insert(ENDED, json!({"requested": true}));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (lookup_entered, finish_lookup) = (entered.clone(), release.clone());
    h.world().clear_attempt_hook = Some(Box::new(move || {
        Box::pin(async move {
            lookup_entered.notify_one();
            finish_lookup.notified().await;
        })
    }));
    let mut reconcile = std::pin::pin!(h.reconcile(DM));
    tokio::select! {
        _ = entered.notified() => {},
        result = &mut reconcile => panic!("reconcile returned before the lookup: {result:?}"),
    }
    let mut choice =
        std::pin::pin!(
            h.bindings
                .switch_conversation(CHANNEL, CHANNEL_ID, DM, SECOND_CANDIDATE)
        );
    assert!(poll_fn(|cx| Poll::Ready(choice.as_mut().poll(cx).is_pending())).await);
    release.notify_one();

    assert_eq!(reconcile.await.unwrap(), Live(CANDIDATE));
    choice.await.unwrap();
    assert_eq!(h.holder(DM), Some(SECOND_CANDIDATE));
    assert_eq!(h.targets()[DM], json!(SECOND_CANDIDATE));
}

#[tokio::test]
async fn live_session_at_transition_is_left_alone_until_it_ends() {
    let harness = Harness::new();
    harness.attach(GROUP, ENDED).await;
    harness.restore(CHANNEL_ID, &[(DM, ENDED)]).await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[ENDED, CANDIDATE]);
    harness.clear_calls();

    // A queued end can arrive after the provider resumed: one lookup, then nothing.
    harness.run().await;
    assert_eq!(harness.calls(), vec![Call::Session(ENDED)]);
    assert_eq!(harness.holder(GROUP), Some(ENDED));
    assert_eq!(harness.holder(DM), Some(ENDED));

    harness.end(false);
    harness.set_live(&[CANDIDATE]);
    harness.run().await;
    assert_eq!(harness.holder(GROUP), None);
    assert_eq!(harness.holder(DM), Some(CANDIDATE));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn group_holder_of_ended_session_is_dropped_without_notice() {
    let harness = Harness::new();
    harness.add(live_session(OTHER, PROJECT_ID));
    harness.attach("dm:7", OTHER).await;
    harness.attach(GROUP, ENDED).await;
    harness.end(false);
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[OTHER, CANDIDATE]);
    let targets_before = harness.targets();
    harness.clear_calls();

    harness.run().await;

    assert_eq!(harness.holder(GROUP), None);
    assert_eq!(harness.holder("dm:7"), Some(OTHER));
    assert_eq!(harness.targets(), targets_before);
    assert_eq!(targets_before, json!({"dm:7": OTHER.to_string()}));
    // Nothing is left to rebind, so no candidates are read and nothing is written or sent.
    assert_eq!(harness.calls(), vec![Call::Session(ENDED)]);
}

#[tokio::test]
async fn dm_holder_rebinds_to_first_candidate_same_project_first() {
    let harness = dm_held_by_ended().await;
    harness.add(live_session(CANDIDATE, OTHER_PROJECT_ID));
    harness.add(live_session(SECOND_CANDIDATE, PROJECT_ID));
    harness.add(live_session(THIRD_CANDIDATE, OTHER_PROJECT_ID));
    harness.add(live_session(FOURTH_CANDIDATE, PROJECT_ID));
    harness.set_live(&[
        CANDIDATE,
        SECOND_CANDIDATE,
        THIRD_CANDIDATE,
        FOURTH_CANDIDATE,
    ]);

    harness.run().await;

    assert_eq!(harness.holder(DM), Some(SECOND_CANDIDATE));
    assert_eq!(harness.targets(), json!({DM: SECOND_CANDIDATE.to_string()}));
    assert!(harness.called(&Call::LiveSessions(LIVE_SESSION_LIMIT)));
    assert!(harness.sends().is_empty());

    // With no same-project session the live order stands.
    let harness = dm_held_by_ended().await;
    harness.add(live_session(THIRD_CANDIDATE, OTHER_PROJECT_ID));
    harness.add(live_session(CANDIDATE, OTHER_PROJECT_ID));
    harness.set_live(&[THIRD_CANDIDATE, CANDIDATE]);

    harness.run().await;

    assert_eq!(harness.holder(DM), Some(THIRD_CANDIDATE));
}

#[tokio::test]
async fn ineligible_candidates_are_skipped() {
    let harness = dm_held_by_ended().await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.add(live_session(SECOND_CANDIDATE, OTHER_PROJECT_ID));
    harness.set_live(&[CANDIDATE, SECOND_CANDIDATE]);
    harness.world().ineligible.insert(CANDIDATE);

    harness.run().await;

    assert_eq!(harness.holder(DM), Some(SECOND_CANDIDATE));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn resumable_session_keeps_managed_targets_but_drops_group_holders() {
    let harness = group_and_managed_held_by_ended(true).await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE]);
    let targets_before = harness.targets();
    harness.clear_calls();

    harness.run().await;

    assert_eq!(harness.holder(GROUP), None);
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert_eq!(harness.holder(TOPIC), Some(ENDED));
    assert_eq!(harness.targets(), targets_before);
    assert_eq!(
        harness.calls(),
        vec![
            Call::Session(ENDED),
            Call::ClearAttempt(ENDED),
            Call::Children(ENDED),
        ]
    );
}

#[tokio::test]
async fn object_clear_attempt_ends_resumability_other_values_keep_it() {
    for (marker, rebinds) in [
        (json!({"requested": true}), true),
        (json!("pending"), false),
        (json!(3), false),
    ] {
        let harness = Harness::new();
        harness.attach(DM, ENDED).await;
        harness.end(true);
        harness.add(live_session(CANDIDATE, PROJECT_ID));
        harness.set_live(&[CANDIDATE]);
        harness.world().clear_attempts.insert(ENDED, marker.clone());

        harness.run().await;

        assert!(harness.called(&Call::ClearAttempt(ENDED)), "{marker}");
        let expected = if rebinds { CANDIDATE } else { ENDED };
        assert_eq!(harness.holder(DM), Some(expected), "{marker}");
        assert_eq!(
            harness.called(&Call::LiveSessions(LIVE_SESSION_LIMIT)),
            rebinds,
            "{marker}"
        );
    }
}

#[tokio::test]
async fn native_clear_successor_is_tried_before_candidates() {
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.end(true);
    let mut spawned = live_session(SPAWNED_CHILD, PROJECT_ID);
    spawned.agent_run_id = Some("run-child".to_owned());
    harness.add(live_session(SUCCESSOR, PROJECT_ID));
    harness.add(live_session(SECOND_SUCCESSOR, PROJECT_ID));
    harness.add(spawned);
    harness.add(expired_session(THIRD_SUCCESSOR, PROJECT_ID));
    harness.world().children.insert(
        ENDED,
        vec![SUCCESSOR, SECOND_SUCCESSOR, SPAWNED_CHILD, THIRD_SUCCESSOR],
    );
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE, SUCCESSOR, SECOND_SUCCESSOR, SPAWNED_CHILD]);

    harness.run().await;

    // The last live successor in creation order, ahead of every candidate.
    assert_eq!(harness.holder(DM), Some(SECOND_SUCCESSOR));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn only_an_expired_terminal_session_without_a_run_is_resumable() {
    type Shape = fn(&mut FallbackSession);
    let cases: [(&str, Shape, bool); 5] = [
        ("expired terminal", |_| {}, false),
        (
            "ended, not expired",
            |session| "archived".clone_into(&mut session.status),
            true,
        ),
        (
            "headless",
            |session| session.session_type = Some("headless".to_owned()),
            true,
        ),
        (
            "no session type",
            |session| session.session_type = None,
            true,
        ),
        (
            "spawned run",
            |session| session.agent_run_id = Some("run-ended".to_owned()),
            true,
        ),
    ];
    for (label, shape, rebinds) in cases {
        let harness = Harness::new();
        harness.restore(CHANNEL_ID, &[(DM, ENDED)]).await;
        harness.end(true);
        if let Some(session) = harness.world().sessions.get_mut(&ENDED) {
            shape(session);
        }
        harness.add(live_session(CANDIDATE, PROJECT_ID));
        harness.set_live(&[CANDIDATE]);
        harness.clear_calls();

        harness.run().await;

        let expected = if rebinds { CANDIDATE } else { ENDED };
        assert_eq!(harness.holder(DM), Some(expected), "{label}");
        // Only a resumable shape reads the clear-attempt marker.
        assert_eq!(
            harness.called(&Call::ClearAttempt(ENDED)),
            !rebinds,
            "{label}"
        );
    }

    // A deleted session is neither live nor resumable: its managed holder is rebound.
    let harness = Harness::new();
    harness.restore(CHANNEL_ID, &[(DM, ENDED)]).await;
    harness.world().sessions.remove(&ENDED);
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE]);
    harness.clear_calls();

    harness.run().await;

    assert_eq!(harness.holder(DM), Some(CANDIDATE));
    assert!(!harness.called(&Call::ClearAttempt(ENDED)));
    assert!(!harness.called(&Call::Children(ENDED)));
}

#[tokio::test]
async fn native_clear_successor_skips_the_auto_attach_check() {
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.end(true);
    harness.add(live_session(SUCCESSOR, PROJECT_ID));
    harness.world().children.insert(ENDED, vec![SUCCESSOR]);
    harness.world().ineligible.insert(SUCCESSOR);
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE, SUCCESSOR]);

    harness.run().await;

    // Only the live candidates go through operator routing; the successor is taken as found.
    assert_eq!(harness.holder(DM), Some(SUCCESSOR));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn successors_without_a_live_one_end_resumability() {
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.end(true);
    harness.add(expired_session(SUCCESSOR, PROJECT_ID));
    harness.world().children.insert(ENDED, vec![SUCCESSOR]);
    harness.add(live_session(CANDIDATE, OTHER_PROJECT_ID));
    harness.set_live(&[CANDIDATE]);

    harness.run().await;

    assert_eq!(harness.holder(DM), Some(CANDIDATE));
}

#[tokio::test]
async fn child_differing_in_one_lineage_field_is_not_a_successor() {
    type Variant = fn(&mut FallbackSession);
    let variants: [(&str, Variant); 7] = [
        ("depth", |child: &mut FallbackSession| child.agent_depth = 1),
        ("source", |child: &mut FallbackSession| {
            "codex".clone_into(&mut child.source);
        }),
        ("machine", |child: &mut FallbackSession| {
            child.machine_id = Some("machine-2".to_owned());
        }),
        ("project", |child: &mut FallbackSession| {
            child.project_id = Some(OTHER_PROJECT_ID);
        }),
        ("run", |child: &mut FallbackSession| {
            child.agent_run_id = Some("run-child".to_owned());
        }),
        ("headless type", |child: &mut FallbackSession| {
            child.session_type = Some("headless".to_owned());
        }),
        ("no type", |child: &mut FallbackSession| {
            child.session_type = None
        }),
    ];
    for (label, vary) in variants {
        let harness = group_and_managed_held_by_ended(true).await;
        let mut child = live_session(SUCCESSOR, PROJECT_ID);
        vary(&mut child);
        harness.add(child);
        harness.world().children.insert(ENDED, vec![SUCCESSOR]);
        harness.set_live(&[SUCCESSOR]);

        harness.run().await;

        assert!(harness.called(&Call::Children(ENDED)), "{label}");
        assert_eq!(harness.holder(GROUP), None, "{label}");
        assert_eq!(harness.holder(DM), Some(ENDED), "{label}");
        assert_eq!(harness.holder(TOPIC), Some(ENDED), "{label}");
        assert!(
            !harness.called(&Call::LiveSessions(LIVE_SESSION_LIMIT)),
            "{label}"
        );
    }
}

#[tokio::test]
async fn refused_candidate_moves_to_the_next() {
    let harness = dm_held_by_ended().await;
    let mut refused = live_session(CANDIDATE, PROJECT_ID);
    "web_chat".clone_into(&mut refused.source);
    harness.add(refused);
    harness.add(live_session(SECOND_CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE, SECOND_CANDIDATE]);

    harness.run().await;

    assert_eq!(harness.holder(DM), Some(SECOND_CANDIDATE));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn all_candidates_refused_clears_and_sends_choose_notice() {
    let harness = dm_held_by_ended().await;
    let mut web_chat = live_session(CANDIDATE, PROJECT_ID);
    "web_chat".clone_into(&mut web_chat.source);
    let mut comms = live_session(SECOND_CANDIDATE, PROJECT_ID);
    "comms".clone_into(&mut comms.source);
    harness.add(web_chat);
    harness.add(comms);
    harness.set_live(&[CANDIDATE, SECOND_CANDIDATE]);

    harness.run().await;

    assert_eq!(harness.holder(DM), None);
    assert_eq!(harness.targets(), json!({}));
    assert_eq!(
        harness.sends(),
        vec![send(
            CHANNEL,
            NO_ELIGIBLE_AVAILABLE_NOTICE,
            json!({"platform_destination": "42"})
        )]
    );
}

#[tokio::test]
async fn no_candidates_sends_none_running_notice() {
    // Nothing live at all.
    let harness = dm_held_by_ended().await;

    harness.run().await;

    assert_eq!(harness.holder(DM), None);
    assert_eq!(
        harness.sends(),
        vec![send(
            CHANNEL,
            NO_ELIGIBLE_RUNNING_NOTICE,
            json!({"platform_destination": "42"})
        )]
    );

    // A live successor that refuses (it holds another chat) is not a candidate.
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.add(live_session(SUCCESSOR, PROJECT_ID));
    harness.attach("dm:99", SUCCESSOR).await;
    harness.end(true);
    harness.world().children.insert(ENDED, vec![SUCCESSOR]);
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[SUCCESSOR, CANDIDATE]);
    {
        let mut world = harness.world();
        world.ineligible.insert(SUCCESSOR);
        world.ineligible.insert(CANDIDATE);
    }

    harness.run().await;

    assert_eq!(harness.holder(DM), None);
    assert_eq!(harness.holder("dm:99"), Some(SUCCESSOR));
    assert_eq!(
        harness.sends(),
        vec![send(
            CHANNEL,
            NO_ELIGIBLE_RUNNING_NOTICE,
            json!({"platform_destination": "42"})
        )]
    );
}

#[tokio::test]
async fn topic_notice_carries_thread_id() {
    let harness = Harness::new();
    harness.attach(TOPIC, ENDED).await;
    harness.end(false);

    harness.run().await;

    assert_eq!(harness.holder(TOPIC), None);
    assert_eq!(
        harness.sends(),
        vec![send(
            CHANNEL,
            NO_ELIGIBLE_RUNNING_NOTICE,
            json!({"platform_destination": "-100", "thread_id": "9"})
        )]
    );
}

#[tokio::test]
async fn non_telegram_or_missing_channel_skips_conversation() {
    for case in ["non-telegram", "missing"] {
        let harness = dm_held_by_ended().await;
        harness.add(live_session(CANDIDATE, PROJECT_ID));
        harness.set_live(&[CANDIDATE]);
        {
            let mut world = harness.world();
            if case == "missing" {
                world.channels.clear();
            } else {
                "slack".clone_into(&mut world.channels[0].channel_type);
            }
        }
        harness.clear_calls();

        harness.run().await;

        assert!(harness.called(&Call::Channel(CHANNEL_ID)), "{case}");
        assert_eq!(harness.holder(DM), Some(ENDED), "{case}");
        assert!(harness.writes().is_empty(), "{case}");
        assert!(harness.sends().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn switch_if_held_refuses_a_changed_or_resumed_holder() {
    // Still held by the ended session: the switch goes through.
    let harness = dm_held_by_ended().await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    let switched = harness
        .bindings
        .switch_if_held(&harness.channel(), DM, ENDED, CANDIDATE)
        .await;
    assert!(matches!(switched, Ok(true)), "{switched:?}");
    assert_eq!(harness.holder(DM), Some(CANDIDATE));
    assert_eq!(harness.targets(), json!({DM: CANDIDATE.to_string()}));

    // The raw holder changed meanwhile.
    let harness = dm_held_by_ended().await;
    harness.add(live_session(OTHER, PROJECT_ID));
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    let replaced = harness
        .bindings
        .switch_conversation(CHANNEL, CHANNEL_ID, DM, OTHER)
        .await;
    assert!(replaced.is_ok(), "{replaced:?}");
    harness.clear_calls();
    let switched = harness
        .bindings
        .switch_if_held(&harness.channel(), DM, ENDED, CANDIDATE)
        .await;
    assert!(matches!(switched, Ok(false)), "{switched:?}");
    assert_eq!(harness.holder(DM), Some(OTHER));
    assert!(harness.writes().is_empty());

    // The ended session resumed: it is the live holder again.
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.clear_calls();
    let switched = harness
        .bindings
        .switch_if_held(&harness.channel(), DM, ENDED, CANDIDATE)
        .await;
    assert!(matches!(switched, Ok(false)), "{switched:?}");
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert!(harness.writes().is_empty());
}

#[tokio::test]
async fn clear_if_ended_waits_for_the_holder_to_end() {
    let harness = Harness::new();
    harness.attach(DM, ENDED).await;
    harness.clear_calls();

    let cleared = harness
        .bindings
        .clear_if_ended(&harness.channel(), DM, ENDED)
        .await;
    assert!(matches!(cleared, Ok(false)), "{cleared:?}");
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert!(harness.writes().is_empty());

    harness.end(false);
    let cleared = harness
        .bindings
        .clear_if_ended(&harness.channel(), DM, ENDED)
        .await;
    assert!(matches!(cleared, Ok(true)), "{cleared:?}");
    assert_eq!(harness.holder(DM), None);
    assert_eq!(harness.targets(), json!({}));
}

#[tokio::test]
async fn channel_error_on_one_conversation_still_processes_the_next() {
    let harness = Harness::new();
    harness
        .world()
        .channels
        .push(telegram_channel(SECOND_CHANNEL_ID, SECOND_CHANNEL));
    harness.restore(CHANNEL_ID, &[(DM, ENDED)]).await;
    harness.restore(SECOND_CHANNEL_ID, &[(DM, ENDED)]).await;
    harness.end(false);
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE]);
    harness.world().failing_channels.insert(CHANNEL_ID);

    harness.run().await;

    assert!(harness.called(&Call::Channel(CHANNEL_ID)));
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert_eq!(
        harness.bindings.raw_holder(SECOND_CHANNEL_ID, DM),
        Some(CANDIDATE)
    );
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn lookup_errors_before_the_rebind_loop_stop_the_run() {
    let cases = [
        (Fail::Session, vec![Call::Session(ENDED)]),
        (
            Fail::ClearAttempt,
            vec![Call::Session(ENDED), Call::ClearAttempt(ENDED)],
        ),
        (
            Fail::Children,
            vec![
                Call::Session(ENDED),
                Call::ClearAttempt(ENDED),
                Call::Children(ENDED),
            ],
        ),
        (
            Fail::LiveSessions,
            vec![
                Call::Session(ENDED),
                Call::ClearAttempt(ENDED),
                Call::Children(ENDED),
                Call::LiveSessions(LIVE_SESSION_LIMIT),
            ],
        ),
    ];
    for (fail, expected) in cases {
        let harness = group_and_managed_held_by_ended(true).await;
        // A successor that is not live ends resumability, so the managed keys are rebound.
        harness.add(expired_session(SUCCESSOR, PROJECT_ID));
        harness.world().children.insert(ENDED, vec![SUCCESSOR]);
        harness.add(live_session(CANDIDATE, PROJECT_ID));
        harness.set_live(&[CANDIDATE]);
        harness.world().failing.insert(fail);
        harness.clear_calls();

        harness.run().await;

        assert_eq!(harness.calls(), expected, "{fail:?}");
        // Only the candidate read comes after the raw scan.
        let group = if fail == Fail::LiveSessions {
            None
        } else {
            Some(ENDED)
        };
        assert_eq!(harness.holder(GROUP), group, "{fail:?}");
        assert_eq!(harness.holder(DM), Some(ENDED), "{fail:?}");
        assert_eq!(harness.holder(TOPIC), Some(ENDED), "{fail:?}");
    }
}

#[tokio::test]
async fn failed_replacement_commit_keeps_previous_holder() {
    let harness = dm_held_by_ended().await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.world().failing.insert(Fail::TargetWrites);
    harness.clear_calls();

    let switched = harness
        .bindings
        .switch_if_held(&harness.channel(), DM, ENDED, CANDIDATE)
        .await;

    assert!(
        matches!(switched, Err(BindingError::Store(_))),
        "{switched:?}"
    );
    assert!(harness.called(&Call::SetTarget {
        channel_id: CHANNEL_ID,
        conversation_id: DM.to_owned(),
        session_id: Some(CANDIDATE),
        retire_sessions: vec![CANDIDATE, ENDED],
    }));
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert_eq!(harness.targets(), json!({DM: ENDED.to_string()}));
    let managed = harness
        .bindings
        .raw_bindings()
        .into_iter()
        .any(|binding| binding.conversation_id == DM && binding.managed);
    assert!(managed, "the managed flag is restored");
}

#[tokio::test]
async fn store_error_on_a_replacement_abandons_the_conversation() {
    let harness = dm_held_by_ended().await;
    harness.add(live_session(CANDIDATE, PROJECT_ID));
    harness.add(live_session(SECOND_CANDIDATE, PROJECT_ID));
    harness.set_live(&[CANDIDATE, SECOND_CANDIDATE]);
    harness.world().failing.insert(Fail::TargetWrites);
    harness.clear_calls();

    harness.run().await;

    // Only a refusal moves on: a store error ends this conversation with no next candidate,
    // no clear and no notice.
    let target_writes: Vec<Call> = harness
        .calls()
        .into_iter()
        .filter(|call| matches!(call, Call::SetTarget { .. }))
        .collect();
    assert_eq!(
        target_writes,
        vec![Call::SetTarget {
            channel_id: CHANNEL_ID,
            conversation_id: DM.to_owned(),
            session_id: Some(CANDIDATE),
            retire_sessions: vec![CANDIDATE, ENDED],
        }]
    );
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert_eq!(harness.targets(), json!({DM: ENDED.to_string()}));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn no_notice_when_the_holder_changed_before_the_clear() {
    let harness = dm_held_by_ended().await;
    harness.add(live_session(OTHER, PROJECT_ID));
    // Another session takes the chat while the fallback looks the channel up.
    let bindings = Arc::clone(&harness.bindings);
    let hook: Hook = Box::new(move || -> BoxFut<'static, ()> {
        Box::pin(async move {
            let attached = bindings.attach_conversation(CHANNEL, DM, OTHER).await;
            assert!(attached.is_ok(), "{attached:?}");
        })
    });
    harness.world().channel_hook = Some(hook);

    harness.run().await;

    assert!(harness.called(&Call::Channel(CHANNEL_ID)));
    assert_eq!(harness.holder(DM), Some(OTHER));
    assert_eq!(harness.targets(), json!({DM: OTHER.to_string()}));
    assert!(harness.sends().is_empty());
}

#[tokio::test]
async fn remove_if_held_refuses_dm_and_managed_keys() {
    let harness = Harness::new();
    harness.attach(GROUP, ENDED).await;
    // A group key is never managed.
    let group_managed: Vec<bool> = harness
        .bindings
        .raw_bindings()
        .into_iter()
        .filter(|binding| binding.conversation_id == GROUP)
        .map(|binding| binding.managed)
        .collect();
    assert_eq!(group_managed, vec![false]);
    harness
        .restore(CHANNEL_ID, &[(DM, ENDED), (TOPIC, ENDED)])
        .await;

    assert!(!harness.bindings.remove_if_held(CHANNEL_ID, DM, ENDED));
    assert_eq!(harness.holder(DM), Some(ENDED));
    assert!(!harness.bindings.remove_if_held(CHANNEL_ID, TOPIC, ENDED));
    assert_eq!(harness.holder(TOPIC), Some(ENDED));
    assert!(harness.bindings.remove_if_held(CHANNEL_ID, GROUP, ENDED));
    assert_eq!(harness.holder(GROUP), None);
}
