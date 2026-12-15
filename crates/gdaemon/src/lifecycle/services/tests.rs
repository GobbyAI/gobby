//! The worker start list over the scripted worker channel: the compiled order against its
//! contract, the request each entry sends, the entries that degrade or are skipped, the failure
//! arms before and after the listener is bound, and the recovery order that follows the list
//! with the listener's bound instant as a respawn's restart horizon.
//!
//! Every scripted reply envelope takes its operation id from its position in the script.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};

use super::{
    EntryOutcome, LIFESPAN_START_ORDER, LifespanEntry, SERVICE_START_ORDER, StartEntry,
    StartListOutcome, run_start_list, run_worker_start,
};
use crate::lifecycle::recovery::driver::{RecoveryDriver, RecoveryRow};
use crate::lifecycle::recovery::{RECOVERY_ORDER, SlotOwner, SlotSpec};
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::{ChannelError, WorkerCallError, WorkerSession};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::startup::progress::StartupProgress;

const GENERATION: u64 = 7;
/// The bind instant a driver is built with.
const BIND_MS: i64 = 1_000;
const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";

/// Every start entry, in the order the tests pass it.
const ALL_ENTRIES: [StartEntry; 16] = [
    StartEntry::MessageProcessor,
    StartEntry::OwnerLoopBindings,
    StartEntry::CoordinationWaits,
    StartEntry::HttpServe,
    StartEntry::WebChatRuntime,
    StartEntry::GenerationEndpointHealth,
    StartEntry::TerminalHost,
    StartEntry::WebsocketServer,
    StartEntry::McpConnections,
    StartEntry::CodeIndexBm25,
    StartEntry::EmbeddingCheck,
    StartEntry::ExpansionCleanup,
    StartEntry::VectorStore,
    StartEntry::CodeIndexTasks,
    StartEntry::UiDevelopmentServer,
    StartEntry::StartupReady,
];

/// The ids of `ALL_ENTRIES`, as the worker's ops name them.
const ENTRY_IDS: [&str; 16] = [
    "message_processor",
    "owner_loop_bindings",
    "coordination_waits",
    "http_serve",
    "web_chat_runtime",
    "generation_endpoint_health",
    "terminal_host",
    "websocket_server",
    "mcp_connections",
    "code_index_bm25",
    "embedding_check",
    "expansion_cleanup",
    "vector_store",
    "code_index_tasks",
    "ui_development_server",
    "startup_ready",
];

/// Every lifespan start, in the order the tests pass it.
const LIFESPAN: [LifespanEntry; 3] = [
    LifespanEntry::PendingInteractionExpire,
    LifespanEntry::InteractiveAttentionMonitor,
    LifespanEntry::SessionLivenessMonitor,
];

const LIFESPAN_IDS: [&str; 3] = [
    "pending_interaction_expire",
    "interactive_attention_monitor",
    "session_liveness_monitor",
];

/// A recovery order of only the barrier's two slots, both run by worker ops.
static BARRIER_ORDER: &[SlotSpec] = &[
    SlotSpec {
        slot: RecoverySlot::HookInboxDrain,
        python_op: Some(DRAIN),
        owner: SlotOwner::R3,
        census: &[],
        hub_only: false,
        node_only: false,
    },
    SlotSpec {
        slot: RecoverySlot::HookBarrierClassification,
        python_op: Some(CLASSIFY),
        owner: SlotOwner::R3,
        census: &[],
        hub_only: false,
        node_only: false,
    },
];

/// What the scripted worker answers to one request.
enum Answer {
    Result(Value),
    OpFailed,
}

/// One reply envelope per answer, numbered by its position in the script.
fn script(answers: impl IntoIterator<Item = Answer>) -> ScriptedChannel {
    ScriptedChannel::replying(answers.into_iter().enumerate().map(|(index, answer)| {
        let operation_id = format!("{GENERATION}:{}", index + 1);
        let envelope = |key: &str, payload: Value| {
            json!({
                "protocol_version": 1,
                "generation": GENERATION,
                "operation_id": operation_id,
                (key): payload,
            })
            .to_string()
            .into_bytes()
        };
        Ok::<_, ChannelError>(match answer {
            Answer::Result(value) => envelope("result", value),
            Answer::OpFailed => envelope("error", json!({"code": "op_failed", "message": "probe"})),
        })
    }))
}

fn new_session() -> WorkerSession {
    WorkerSession::new(GENERATION).expect("a nonzero generation")
}

/// A start op's reply when it ran its start.
fn ran(entry: &str, result: Value) -> Answer {
    Answer::Result(json!({"entry": entry, "ran": true, "result": result}))
}

/// A start op's reply when it returned without running its start.
fn not_run(entry: &str, result: Value) -> Answer {
    Answer::Result(json!({"entry": entry, "ran": false, "result": result}))
}

/// The worker's replies to a healthy list. `bm25_ready` is the index's answer; an unready index
/// leaves `code_index_tasks` unsent, so it gets no reply.
fn healthy_replies(bm25_ready: bool) -> Vec<Answer> {
    ENTRY_IDS
        .iter()
        .filter(|id| bm25_ready || **id != "code_index_tasks")
        .map(|id| match *id {
            "http_serve" => ran(id, json!({"bound": true})),
            "code_index_bm25" => ran(id, json!(bm25_ready)),
            _ => ran(id, Value::Null),
        })
        .collect()
}

/// The request a healthy list sends for entry `id`: its op and its params.
fn request(id: &str) -> (String, Value) {
    let params = match id {
        "http_serve" => json!({ "lifespan": LIFESPAN_IDS }),
        "code_index_tasks" => json!({ "bm25_ready": true }),
        _ => json!({}),
    };
    (format!("services.start.{id}"), params)
}

/// The requests of a healthy list, in order.
fn healthy_requests(bm25_ready: bool) -> Vec<(String, Value)> {
    ENTRY_IDS
        .iter()
        .filter(|id| bm25_ready || **id != "code_index_tasks")
        .map(|id| request(id))
        .collect()
}

/// The op names of the first `count` requests of a healthy list with a ready index.
fn first_ops(count: usize) -> Vec<String> {
    healthy_requests(true)
        .into_iter()
        .take(count)
        .map(|(op, _)| op)
        .collect()
}

/// Each request's op and params, in the order sent.
fn sent(channel: &ScriptedChannel) -> Vec<(String, Value)> {
    channel
        .requests
        .iter()
        .map(|request| {
            let value: Value = serde_json::from_slice(request).unwrap_or(Value::Null);
            let op = value["body"]["op"].as_str().unwrap_or_default().to_owned();
            (op, value["body"]["params"].clone())
        })
        .collect()
}

fn ops(channel: &ScriptedChannel) -> Vec<String> {
    sent(channel).into_iter().map(|(op, _)| op).collect()
}

fn invoked(outcome: &StartListOutcome) -> Vec<StartEntry> {
    outcome.entries.iter().map(|(entry, _)| *entry).collect()
}

fn outcome_of(outcome: &StartListOutcome, entry: StartEntry) -> Option<EntryOutcome> {
    outcome
        .entries
        .iter()
        .find(|(invoked, _)| *invoked == entry)
        .map(|(_, outcome)| outcome.clone())
}

/// The entry a start that ended before bind names.
fn before_bind_entry(result: &Result<StartListOutcome, WorkerStartError>) -> Option<&'static str> {
    match result {
        Err(WorkerStartError::Recovery {
            step: "start_list",
            cause: RecoveryFailure::StartBeforeBind { entry },
        }) => Some(*entry),
        _ => None,
    }
}

/// The drain's reply: its seven fields and the dataclass tag the worker's encoder adds.
fn drain_reply() -> Answer {
    Answer::Result(json!({
        "replayed": 0,
        "timed_out": false,
        "unresolved_run_ids": [],
        "unresolved_session_ids": [],
        "residue_hook_count": 0,
        "live_hook_count": 0,
        "receipt_count": 0,
        "_type": "HookInboxBarrierResult",
    }))
}

/// A settled, safe classification with no queued run.
fn clean_classification() -> Answer {
    Answer::Result(json!({
        "settled": true,
        "session_recovery_safe": true,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    }))
}

/// The restart horizon the drain was sent, when it was sent.
fn drained_horizon(channel: &ScriptedChannel) -> Option<Value> {
    sent(channel)
        .into_iter()
        .find(|(op, _)| op == DRAIN)
        .map(|(_, params)| params["restart_horizon_ms"].clone())
}

/// A startup row that records nothing.
struct QuietRow;

impl RecoveryRow for QuietRow {
    fn pending(&self) {}

    fn ready(&self) {}

    fn record(&self, _name: &'static str, _outcome: StepOutcome) {}
}

/// A driver over the barrier's two slots, built with the bind instant `BIND_MS`.
fn barrier_driver() -> RecoveryDriver {
    RecoveryDriver::new(
        BARRIER_ORDER,
        Vec::new(),
        Vec::new(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        BIND_MS,
    )
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

fn contract_ids(contract: &Value, key: &str) -> Vec<String> {
    contract[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array"))
        .iter()
        .map(|id| {
            id.as_str()
                .unwrap_or_else(|| panic!("{key} holds strings"))
                .to_owned()
        })
        .collect()
}

/// The compiled start order and lifespan list equal the start list contract, entry for entry:
/// `generation_endpoint_health` right after `web_chat_runtime`, and `code_index_tasks` after
/// `vector_store` and before `ui_development_server`.
#[test]
fn the_compiled_start_order_equals_the_start_list_contract() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/worker_start_list.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let contract: Value =
        serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()));
    let compiled: Vec<String> = SERVICE_START_ORDER
        .iter()
        .map(|entry| entry.name().to_owned())
        .collect();
    assert_eq!(compiled, contract_ids(&contract, "entries"));
    let lifespan: Vec<String> = LIFESPAN_START_ORDER
        .iter()
        .map(|entry| entry.name().to_owned())
        .collect();
    assert_eq!(lifespan, contract_ids(&contract, "lifespan"));
    let position = |id: &str| compiled.iter().position(|name| name == id);
    assert_eq!(
        position("generation_endpoint_health"),
        position("web_chat_runtime").map(|at| at + 1),
    );
    let tasks = (
        position("vector_store"),
        position("code_index_tasks"),
        position("ui_development_server"),
    );
    assert!(
        matches!(tasks, (Some(store), Some(index), Some(ui)) if store < index && index < ui),
        "code_index_tasks sits between vector_store and ui_development_server: {tasks:?}"
    );
}

/// A healthy list invokes every entry once, in order, each with its op and params: the lifespan
/// list for `http_serve` and the index's readiness for `code_index_tasks`.
#[tokio::test]
async fn the_driver_invokes_each_entry_in_order_with_its_params() {
    let mut channel = script(healthy_replies(true));
    let mut session = new_session();
    let result = run_start_list(&mut channel, &mut session, &ALL_ENTRIES, &LIFESPAN).await;
    assert_eq!(sent(&channel), healthy_requests(true));
    let outcome = result.expect("a healthy list returns Ok");
    assert!(outcome.bound, "http_serve reported its listener bound");
    assert_eq!(invoked(&outcome), ALL_ENTRIES.to_vec());
    assert_eq!(
        outcome_of(&outcome, StartEntry::HttpServe),
        Some(EntryOutcome::Ran(json!({"bound": true}))),
    );
}

/// An index that is not ready, whether the op ran or skipped it, leaves `code_index_tasks`
/// unsent, and the list goes on to `ui_development_server`.
#[tokio::test]
async fn an_unready_bm25_index_skips_the_code_index_tasks() {
    let skipped_repair = || not_run("code_index_bm25", json!(false));
    for skipped in [false, true] {
        let mut replies = healthy_replies(false);
        if skipped {
            replies[9] = skipped_repair();
        }
        let mut channel = script(replies);
        let mut session = new_session();
        let result = run_start_list(&mut channel, &mut session, &ALL_ENTRIES, &LIFESPAN).await;
        assert_eq!(
            sent(&channel),
            healthy_requests(false),
            "skipped: {skipped}"
        );
        let outcome = result.expect("the list returns Ok");
        assert!(
            !invoked(&outcome).contains(&StartEntry::CodeIndexTasks),
            "code_index_tasks never runs on an unready index"
        );
        let expected = if skipped {
            EntryOutcome::NotRun
        } else {
            EntryOutcome::Ran(json!(false))
        };
        assert_eq!(
            outcome_of(&outcome, StartEntry::CodeIndexBm25),
            Some(expected)
        );
    }
}

/// A websocket server whose start degraded reports that it ran, and the next entry is invoked.
#[tokio::test]
async fn a_degraded_websocket_server_reports_ran_and_the_list_continues() {
    let mut channel = script(healthy_replies(true));
    let mut session = new_session();
    let result = run_start_list(&mut channel, &mut session, &ALL_ENTRIES, &LIFESPAN).await;
    let sent_ops = ops(&channel);
    let after = sent_ops
        .iter()
        .position(|op| op == "services.start.websocket_server")
        .and_then(|at| sent_ops.get(at + 1))
        .cloned();
    assert_eq!(after.as_deref(), Some("services.start.mcp_connections"));
    let outcome = result.expect("the list returns Ok");
    assert_eq!(
        outcome_of(&outcome, StartEntry::WebsocketServer),
        Some(EntryOutcome::Ran(Value::Null)),
    );
}

/// A processor whose start failed answers that it did not run, with its error, and the list
/// goes on to `owner_loop_bindings` and to the end.
#[tokio::test]
async fn a_failed_processor_start_lets_the_list_continue() {
    let mut replies = healthy_replies(true);
    replies[0] = Answer::Result(json!({
        "entry": "message_processor",
        "ran": false,
        "result": null,
        "error": "probe",
    }));
    let mut channel = script(replies);
    let mut session = new_session();
    let result = run_start_list(&mut channel, &mut session, &ALL_ENTRIES, &LIFESPAN).await;
    assert_eq!(sent(&channel), healthy_requests(true));
    let outcome = result.expect("the list returns Ok");
    assert_eq!(
        outcome.entries.first(),
        Some(&(StartEntry::MessageProcessor, EntryOutcome::NotRun)),
    );
    assert!(outcome.bound, "the list still binds its listener");
}

/// A failure at `owner_loop_bindings`, `coordination_waits` or `http_serve` ends the start with
/// the entry's name before bind: no later entry is invoked and the recovery order never runs.
#[tokio::test]
async fn an_op_failure_before_bind_ends_the_start_without_the_recovery_order() {
    for (failing, entry) in [
        (1, "owner_loop_bindings"),
        (2, "coordination_waits"),
        (3, "http_serve"),
    ] {
        let mut replies: Vec<Answer> = healthy_replies(true).into_iter().take(failing).collect();
        replies.push(Answer::OpFailed);
        let mut channel = script(replies);
        let mut session = new_session();
        let driver = barrier_driver();
        driver.begin_round(&QuietRow);
        let result = run_worker_start(
            &mut channel,
            &mut session,
            &ALL_ENTRIES,
            &LIFESPAN,
            Some(&driver),
            &QuietRow,
            &|| {},
        )
        .await;
        assert_eq!(before_bind_entry(&result), Some(entry), "{result:?}");
        assert_eq!(ops(&channel), first_ops(failing + 1), "failing at {entry}");
    }
}

/// A list that ends with its listener unbound, because `http_serve` answered unbound or was not
/// in the list, ends the start as a failure of `http_serve` before bind, and the recovery order
/// never runs.
#[tokio::test]
async fn an_unbound_list_ends_the_start_without_the_recovery_order() {
    let mut replies: Vec<Answer> = healthy_replies(true).into_iter().take(3).collect();
    replies.push(ran("http_serve", json!({"bound": false})));
    let mut channel = script(replies);
    let mut session = new_session();
    let driver = barrier_driver();
    driver.begin_round(&QuietRow);
    let result = run_worker_start(
        &mut channel,
        &mut session,
        &ALL_ENTRIES,
        &LIFESPAN,
        Some(&driver),
        &QuietRow,
        &|| {},
    )
    .await;
    assert_eq!(before_bind_entry(&result), Some("http_serve"), "{result:?}");
    assert_eq!(ops(&channel), first_ops(4));

    let mut channel = script([ran("message_processor", Value::Null)]);
    let mut session = new_session();
    let driver = barrier_driver();
    driver.begin_round(&QuietRow);
    let result = run_worker_start(
        &mut channel,
        &mut session,
        &[StartEntry::MessageProcessor],
        &LIFESPAN,
        Some(&driver),
        &QuietRow,
        &|| {},
    )
    .await;
    assert_eq!(before_bind_entry(&result), Some("http_serve"), "{result:?}");
    assert_eq!(ops(&channel), first_ops(1));
}

/// An entry that fails after bind is recorded and ends the list there: `startup_ready` is never
/// invoked, the start returns bound, and the recovery order runs.
#[tokio::test]
async fn an_op_failure_after_bind_ends_the_list_and_the_recovery_order_runs() {
    let failing = 14;
    let mut replies: Vec<Answer> = healthy_replies(true).into_iter().take(failing).collect();
    replies.push(Answer::OpFailed);
    replies.push(drain_reply());
    replies.push(clean_classification());
    let mut channel = script(replies);
    let mut session = new_session();
    let driver = barrier_driver();
    driver.begin_round(&QuietRow);
    let result = run_worker_start(
        &mut channel,
        &mut session,
        &ALL_ENTRIES,
        &LIFESPAN,
        Some(&driver),
        &QuietRow,
        &|| {},
    )
    .await;
    let mut expected = first_ops(failing + 1);
    expected.extend([DRAIN.to_owned(), CLASSIFY.to_owned()]);
    assert_eq!(ops(&channel), expected);
    let outcome = result.expect("a failure after bind does not end the start");
    assert!(outcome.bound, "the listener stays bound");
    assert_eq!(
        outcome.entries.last(),
        Some(&(
            StartEntry::UiDevelopmentServer,
            EntryOutcome::OpFailed("probe".to_owned())
        )),
    );
    assert!(
        !invoked(&outcome).contains(&StartEntry::StartupReady),
        "startup_ready is never invoked after a failed entry"
    );
}

/// An entry whose reply misses its deadline is an unknown outcome: the start ends as a crash
/// and no later entry is invoked.
#[tokio::test(start_paused = true)]
async fn an_entry_past_its_deadline_is_an_unknown_outcome() {
    let mut channel =
        script(healthy_replies(true)).delayed(Duration::from_secs(300) + Duration::from_secs(1));
    let mut session = new_session();
    let result = run_start_list(&mut channel, &mut session, &ALL_ENTRIES, &LIFESPAN).await;
    assert!(
        matches!(
            &result,
            Err(WorkerStartError::Recovery {
                step: "start_list",
                cause: RecoveryFailure::Call(WorkerCallError::Unknown(_)),
            })
        ),
        "{result:?}"
    );
    assert_eq!(ops(&channel), first_ops(1));
}

/// A first spawn's order keeps the start's bind instant as its restart horizon, whatever the
/// listener's bound instant was.
#[tokio::test]
async fn a_first_spawn_drains_from_the_start_bind_instant() {
    let mut replies = healthy_replies(true);
    replies.push(drain_reply());
    replies.push(clean_classification());
    let mut channel = script(replies);
    let mut session = new_session();
    let driver = barrier_driver();
    driver.begin_round(&QuietRow);
    let result = run_worker_start(
        &mut channel,
        &mut session,
        &ALL_ENTRIES,
        &LIFESPAN,
        Some(&driver),
        &QuietRow,
        &|| {},
    )
    .await;
    let mut expected = first_ops(16);
    expected.extend([DRAIN.to_owned(), CLASSIFY.to_owned()]);
    assert_eq!(ops(&channel), expected);
    assert_eq!(drained_horizon(&channel), Some(json!(BIND_MS)));
    assert!(result.is_ok(), "{result:?}");
}

/// A respawn's order drains from the instant this spawn's listener reported bound, which comes
/// after the instant its initialize phases returned.
#[tokio::test]
async fn a_respawn_drains_from_the_listener_bound_instant() {
    let mut replies = healthy_replies(true);
    replies.push(drain_reply());
    replies.push(clean_classification());
    let mut channel = script(replies).delayed(Duration::from_millis(5));
    let mut session = new_session();
    let driver = barrier_driver();
    driver.begin_round(&QuietRow);
    driver.note_spawned();
    driver.begin_round(&QuietRow);
    let phases_done_ms = now_ms();
    let result = run_worker_start(
        &mut channel,
        &mut session,
        &ALL_ENTRIES,
        &LIFESPAN,
        Some(&driver),
        &QuietRow,
        &|| {},
    )
    .await;
    let mut expected = first_ops(16);
    expected.extend([DRAIN.to_owned(), CLASSIFY.to_owned()]);
    assert_eq!(ops(&channel), expected);
    let outcome = result.expect("a healthy respawn returns Ok");
    assert!(
        outcome
            .bound_ms
            .is_some_and(|bound_ms| bound_ms > phases_done_ms),
        "the bound instant {:?} comes after the phases' end {phases_done_ms}",
        outcome.bound_ms
    );
    assert_eq!(drained_horizon(&channel), outcome.bound_ms.map(Value::from));
}

/// The communications slot runs its worker op, and only outside node mode.
#[test]
fn the_communications_slot_runs_its_worker_op_outside_node_mode() {
    let spec = RECOVERY_ORDER
        .iter()
        .find(|spec| spec.slot == RecoverySlot::CommunicationsStart)
        .map(|spec| (spec.python_op, spec.hub_only, spec.node_only));
    assert_eq!(
        spec,
        Some((Some("services.communications_start"), true, false))
    );
}

/// A start op's `errors` member reaches the startup row as declared subsystem ids, each with
/// the fixed reason only. Each id is checked against the closed set and recorded once; an
/// undeclared id, a non-string or a non-list is ignored and changes neither `ran` nor
/// `result`. A reply without the member, which an older worker sends, records nothing.
#[tokio::test]
async fn a_start_op_errors_member_reaches_the_row_as_declared_ids_only() {
    let position = |id: &str| {
        ENTRY_IDS
            .iter()
            .position(|entry| *entry == id)
            .expect("a listed entry")
    };
    let mut replies = healthy_replies(true);
    replies[position("mcp_connections")] = Answer::Result(json!({
        "entry": "mcp_connections",
        "ran": true,
        "result": null,
        "errors": ["mcp_servers", "websocket_server", "probe id", 7, "mcp_servers"],
    }));
    replies[position("embedding_check")] = Answer::Result(json!({
        "entry": "embedding_check",
        "ran": true,
        "result": null,
        "errors": "embeddings",
    }));
    let mut channel = script(replies);
    let mut session = new_session();
    let progress = StartupProgress::new();
    let outcome = run_worker_start(
        &mut channel,
        &mut session,
        &ALL_ENTRIES,
        &LIFESPAN,
        None,
        &progress,
        &|| {},
    )
    .await
    .expect("a list whose entries ran returns Ok");
    assert_eq!(
        outcome_of(&outcome, StartEntry::McpConnections),
        Some(EntryOutcome::Ran(Value::Null))
    );
    let body: Value = serde_json::from_slice(&progress.body()).expect("the body is JSON");
    assert_eq!(
        body["errors"],
        json!([{"subsystem": "mcp_servers", "error": "failed; see the daemon log"}])
    );

    let mut channel = script(healthy_replies(true));
    let mut session = new_session();
    let progress = StartupProgress::new();
    run_worker_start(
        &mut channel,
        &mut session,
        &ALL_ENTRIES,
        &LIFESPAN,
        None,
        &progress,
        &|| {},
    )
    .await
    .expect("an older worker's list returns Ok");
    let body: Value = serde_json::from_slice(&progress.body()).expect("the body is JSON");
    assert_eq!(body["errors"], json!([]));
}
