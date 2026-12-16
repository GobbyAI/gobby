//! The recorded communications cases (`tests/contracts/v3/comms_*.json`) replayed through the
//! front door against the native communications family, by the differential tripwire: the
//! proxy leg answers the recording, the native leg's proxy target is a tripwire, and a request
//! that reaches it is a fall-through, never a match.
//!
//! Every case is recorded with the `operator` credential, the bootstrap key, which the corpus
//! strips from the request. `run_differential` presents each case as recorded, so its native
//! leg would meet 401 `missing_auth`. This driver runs the same two legs through a door that
//! presents and resolves the replay key in its place (`Presents::ReplayKey`), so the native
//! family sees the keyed operator the recorder was.
//!
//! The recording's seed is a series of HTTP sends through Python's adapters. The driver plants
//! the rows those sends left in place of running them, from the recordings themselves: the
//! channels the manifest's startup block for the case's family writes, then one message row a
//! send, into an isolated run database the family's pool reads.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_comms::family::CommsFamily;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use serde_json::{Map, Value, json};

use super::backend::stub_target_task;
use super::corpus::{Case, parse_case};
use super::differential::{Observation, Verdict, compare_legs};
use super::platform_http::{case_target, send_case};
use super::{Backends, Door, Presents, expanded, open_window, start_door_task};
use crate::fixture_database::ready_database;

/// The message list case and the ledger row every list case replays.
const MESSAGE_LIST_CASE: &str = "comms_messages";
const MESSAGE_LIST_KEY: &str = "HTTP GET /api/comms/messages";

/// The row captures an excluded seed send's row is built from, by the send's kind: a telegram
/// send fails for want of a destination, a slack send is sent, a slack webhook is inbound.
const TELEGRAM_SEND_CAPTURE: &str = "comms_ext_messages_row_failed";
const SLACK_SEND_CAPTURE: &str = "comms_ext_messages_row_outbound_sent";
const WEBHOOK_CAPTURE: &str = "comms_ext_messages_row_inbound_threaded";

/// The user, machine and project a planted session hangs from, as `store_reads.rs` plants
/// them: a recorded row's session and identity reference rows its recording does not capture.
const PARENT_MACHINE: &str = "7c1d2e3f-0000-4000-8000-0000000000c2";
const PARENT_PROJECT: &str = "7c1d2e3f-0000-4000-8000-0000000000c3";
const PARENT_ROWS: &str = "
INSERT INTO users (id, email, name, password_hash)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000c1', 'comms-replay@test.local', 'test', 'x');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000c2', 'comms-replay',
        '7c1d2e3f-0000-4000-8000-0000000000c1');
INSERT INTO projects (id, name)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000c3', 'comms-replay');
";

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn read_json(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(v3_dir().join(name)).expect("read the file"))
        .expect("a JSON file")
}

/// One statement inserting `row` into `table`, naming only the row's columns, each cast by
/// the column's own type.
fn insert_row(table: &str, row: &Value) -> String {
    let fields = row.as_object().expect("a row object");
    let columns = fields.keys().cloned().collect::<Vec<_>>().join(", ");
    let text = row.to_string();
    assert!(!text.contains("$seed$"), "the row text quotes cleanly");
    format!(
        "INSERT INTO {table} ({columns}) SELECT {columns} \
         FROM jsonb_populate_record(NULL::{table}, $seed${text}$seed$::jsonb);\n"
    )
}

/// `value` with each `@uuid:N@` replaced by a fixed uuid distinct per `group` and ordinal:
/// group 1 for the rows a recorded response returned, so its first id stays
/// `00000000-0000-4000-8000-000100000001`, and one group a built row above that.
fn resolve_ids(value: &Value, group: u16) -> Value {
    match value {
        Value::String(text) => match text
            .strip_prefix("@uuid:")
            .and_then(|rest| rest.strip_suffix('@'))
            .and_then(|ordinal| ordinal.parse::<u32>().ok())
        {
            Some(ordinal) => json!(format!("00000000-0000-4000-8000-{group:04x}{ordinal:08x}")),
            None => value.clone(),
        },
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| resolve_ids(item, group)).collect())
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), resolve_ids(item, group)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The `created_at` planted for the seed send at `index`: one second apart in seed order. The
/// recordings mask every `created_at`; the order is what the list reads.
fn seed_instant(index: usize) -> String {
    format!("2026-01-02T03:{:02}:{:02}Z", index / 60, index % 60)
}

/// What one recorded seed send wrote: its channel, content and session, and the row capture
/// of its kind.
struct SeedSend {
    channel_id: Value,
    content: Value,
    session_id: Value,
    capture: &'static str,
}

fn seed_send(send: &Value, channels: &[Value]) -> SeedSend {
    let path = send["path"].as_str().expect("a seed path");
    let body = &send["body"];
    let (name, content, session_id, webhook) = if path == "/api/comms/send" {
        let session = body.get("session_id").cloned().unwrap_or(Value::Null);
        (
            body["channel_name"].as_str(),
            body["content"].clone(),
            session,
            false,
        )
    } else if let Some(name) = path.strip_prefix("/api/comms/webhooks/") {
        (Some(name), body["event"]["text"].clone(), Value::Null, true)
    } else {
        panic!("a seed send this driver does not plant: {path}");
    };
    let channel = channels
        .iter()
        .find(|channel| channel["name"].as_str() == name)
        .expect("the send's startup channel");
    let capture = match (webhook, channel["channel_type"].as_str()) {
        (true, _) => WEBHOOK_CAPTURE,
        (false, Some("telegram")) => TELEGRAM_SEND_CAPTURE,
        (false, Some("slack")) => SLACK_SEND_CAPTURE,
        (false, other) => panic!("no row capture for a {other:?} send"),
    };
    SeedSend {
        channel_id: channel["id"].clone(),
        content,
        session_id,
        capture,
    }
}

/// The row an excluded send left: the capture of its kind, with the send's channel, content
/// and session.
fn built_row(send: &SeedSend, group: u16, instant: &str) -> Map<String, Value> {
    let recording = read_json(&format!("{}.json", send.capture));
    let delta = recording["db_delta"]
        .as_array()
        .expect("the capture's db_delta")
        .iter()
        .find(|delta| delta["table"] == "comms_messages")
        .expect("the capture's message delta");
    let mut row = resolve_ids(&delta["recorded"]["added"][0], group)
        .as_object()
        .cloned()
        .expect("a captured message row");
    assert_eq!(
        row.insert("created_at".to_owned(), json!(instant)),
        Some(json!("@ts:1@"))
    );
    row.insert("channel_id".to_owned(), send.channel_id.clone());
    row.insert("content".to_owned(), send.content.clone());
    row.insert("session_id".to_owned(), send.session_id.clone());
    row
}

/// The session and identity `row` names, each planted once.
fn parent_rows(row: &Map<String, Value>, planted: &mut BTreeSet<String>) -> String {
    let mut sql = String::new();
    if let Some(session) = row["session_id"].as_str()
        && planted.insert(session.to_owned())
    {
        let session_row = json!({
            "id": session,
            "external_id": session,
            "machine_id": PARENT_MACHINE,
            "source": "test",
            "project_id": PARENT_PROJECT,
        });
        sql.push_str(&insert_row("sessions", &session_row));
    }
    if let Some(identity) = row["identity_id"].as_str()
        && planted.insert(identity.to_owned())
    {
        let user = &row["metadata_json"]["external_user_id"];
        let identity_row = json!({
            "id": identity,
            "channel_id": row["channel_id"],
            "external_user_id": user,
            "external_username": user,
            "session_id": row["session_id"],
        });
        sql.push_str(&insert_row("comms_identities", &identity_row));
    }
    sql
}

/// The rows the recording's seed sends left, from the recordings: the manifest's startup
/// channels for the case's family, the parents a planted session hangs from, then one message
/// row a send, in seed order. A row the recorded response returned is planted verbatim, its
/// `@uuid:N@` fixed and its masked `created_at` given; a row the case's query excluded is
/// built from the row capture of the send's kind. The session and identity a row names are
/// planted before it.
fn seed_rows(raw: &Value) -> String {
    let manifest = read_json("manifest.json");
    let family = raw["family"].as_str().expect("the case family");
    let channels = manifest["startup"][family]["channels"]
        .as_array()
        .expect("the family's startup channels");
    let mut sql = String::new();
    for channel in channels {
        let mut row = Map::new();
        for column in ["id", "channel_type", "name", "enabled"] {
            row.insert(column.to_owned(), channel[column].clone());
        }
        row.insert("config_json".to_owned(), channel["config"].clone());
        sql.push_str(&insert_row("comms_channels", &Value::Object(row)));
    }
    sql.push_str(PARENT_ROWS);
    let mut returned: Vec<Option<Value>> = raw["response"]["body"]
        .as_array()
        .map(|rows| rows.iter().cloned().map(Some).collect())
        .unwrap_or_default();
    let sends = raw["seed"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|seed| seed.get("http"));
    let mut planted = BTreeSet::new();
    for (index, send) in sends.enumerate() {
        let send = seed_send(send, channels);
        let instant = seed_instant(index);
        let recorded = returned
            .iter_mut()
            .find(|row| {
                row.as_ref()
                    .is_some_and(|row| row["content"] == send.content)
            })
            .and_then(Option::take);
        let row = match recorded {
            Some(recorded) => {
                let mut row = resolve_ids(&recorded, 1)
                    .as_object()
                    .cloned()
                    .expect("a message row");
                assert_eq!(
                    row.insert("created_at".to_owned(), json!(instant)),
                    Some(json!("@mask@"))
                );
                row
            }
            None => {
                let group = u16::try_from(index + 2).expect("a seed group");
                built_row(&send, group, &instant)
            }
        };
        sql.push_str(&parent_rows(&row, &mut planted));
        sql.push_str(&insert_row("comms_messages", &Value::Object(row)));
    }
    assert!(
        returned.iter().all(Option::is_none),
        "every returned row is a seed send's"
    );
    sql
}

fn recorded_case(name: &str) -> Case {
    let path = v3_dir().join(format!("{name}.json"));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read the case"))
        .expect("a JSON case");
    parse_case(&raw).expect("the case loads")
}

/// One leg: the case's request, keyed with the replay key, through a door serving `family`
/// on `backend` whose proxy target is `target`. The route map names the family by its own
/// name, which a case of a wider corpus family (`comms_ext`) does not carry.
async fn leg(
    case: &Case,
    family: &'static dyn RouteFamily<FrontDoorState>,
    backend: RouteBackend,
    target: SocketAddr,
    home: &Path,
) -> Observation {
    let door = Door {
        families: vec![family],
        context: None,
        presents: Presents::ReplayKey,
    };
    let mut request = case.request.clone().expect("a request");
    request["headers"]["authorization"] = json!(door.bearer().expect("the replay key"));
    let backends = Backends::new([(family.name(), backend)]);
    let (addr, task) = start_door_task(&door, &backends, target, home).await;
    let response = send_case(addr, &request, case).await;
    task.abort();
    Observation {
        response: response.expect("the leg answers"),
        ..Observation::default()
    }
}

/// A replayed case: the differential verdict and the status the native leg answered.
struct Replayed {
    verdict: Verdict,
    native_status: Value,
}

/// The proxy leg against the recording, then the native leg against a tripwire. Legs that
/// answer different statuses differ at the status: the case's normalizers address the recorded
/// body's shape, which a native error body does not have, so they are applied only to legs
/// whose statuses agree.
async fn operator_differential(
    case: &Case,
    family: &'static dyn RouteFamily<FrontDoorState>,
    home: &Path,
) -> Replayed {
    let window = open_window();
    let recorded = expanded(case.response.clone().expect("a recorded response"), &window);
    let target = case_target(case, &recorded).await;
    let proxied = leg(case, family, RouteBackend::Proxy, target.addr, home).await;
    target.stop().await.expect("the recorded target closes");

    let (tripwire, reached, task) = stub_target_task().await;
    let native = leg(case, family, RouteBackend::Native, tripwire, home).await;
    task.abort();
    let native_status = native.response["status"].clone();
    let verdict = if !reached.lock().expect("tripwire").is_empty() {
        Verdict::NativeFallthrough
    } else if proxied.response["status"] != native_status {
        Verdict::Diff {
            pointer: "/response/status".to_owned(),
        }
    } else {
        compare_legs(case, &window, &proxied, &native).expect("the legs compare")
    };
    Replayed {
        verdict,
        native_status,
    }
}

/// The recorded message list case `name` replayed through the native family over a fresh run
/// database holding its seed rows. `None` when no test hub is configured.
fn replay_message_list(name: &str) -> Option<Replayed> {
    let case = recorded_case(name);
    let raw = read_json(&format!("{name}.json"));
    assert_eq!(
        raw["ledger_key"], MESSAGE_LIST_KEY,
        "the replayed ledger row"
    );
    let run = ready_database()?;
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .batch_execute(&seed_rows(&raw))
        .expect("plant the seed rows");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let home = tempfile::tempdir().expect("home");
    let replayed = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-comms-replay".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let family: &'static CommsFamily =
            Box::leak(Box::new(CommsFamily::with_pool(Arc::new(pool))));
        operator_differential(&case, family, home.path()).await
    });
    drop(runtime);
    Some(replayed)
}

/// COMMS-1 A1.1: the recorded unfiltered message lists replay through the native family with
/// no request reaching Python, every column in Python's `asdict` shape, newest first
/// (`src/gobby/servers/routes/communications.py:271`): the one recorded outbound message,
/// four rows across both channels, and fifty of fifty-five rows under the default limit.
#[test]
fn recorded_message_list_replays_natively() {
    for name in [
        MESSAGE_LIST_CASE,
        "comms_ext_messages_list_order",
        "comms_ext_messages_list_default_limit",
    ] {
        let Some(replayed) = replay_message_list(name) else {
            return;
        };
        assert_eq!(replayed.verdict, Verdict::Match, "{name}");
    }
}

/// COMMS-1 A1.1: `channel_id` keeps one channel's rows.
#[test]
fn message_list_by_channel_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_by_channel") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: `direction` keeps the inbound webhook row, with its identity and session.
#[test]
fn message_list_by_direction_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_by_direction") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: `session_id` keeps the session-bound send.
#[test]
fn message_list_by_session_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_by_session") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: `limit` and `offset` page the newest-first list.
#[test]
fn message_list_page_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_page") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: a page of one channel's rows.
#[test]
fn message_list_channel_page_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_channel_page") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: a `direction` outside the literal answers FastAPI's 422 detail.
#[test]
fn message_list_bad_direction_refusal_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_bad_direction") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: `limit=0` answers FastAPI's 422 detail.
#[test]
fn message_list_limit_zero_refusal_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_limit_zero") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: `limit=1001` answers FastAPI's 422 detail.
#[test]
fn message_list_limit_over_max_refusal_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_limit_over_max") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1: `offset=-1` answers FastAPI's 422 detail.
#[test]
fn message_list_offset_negative_refusal_replays_natively() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_offset_negative") {
        assert_eq!(replayed.verdict, Verdict::Match);
    }
}

/// COMMS-1 A1.1, a recorded difference: Python answers a non-uuid `channel_id` with 500
/// (`comms_ext_messages_list_channel_not_uuid`); the native family refuses it with 422
/// (coordinator ruling R1). Its parity-waiver entry lands in CP-WAVE3-CUT's activation commit.
#[test]
fn message_list_rejects_a_non_uuid_channel_id_with_422() {
    if let Some(replayed) = replay_message_list("comms_ext_messages_list_channel_not_uuid") {
        assert_ne!(
            replayed.verdict,
            Verdict::NativeFallthrough,
            "the native family answers"
        );
        assert_eq!(replayed.native_status, json!(422));
    }
}
