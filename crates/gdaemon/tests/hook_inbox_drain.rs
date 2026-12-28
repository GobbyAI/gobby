//! The hub's startup inbox drain, one pass, called directly while nothing registers it.
//!
//! Python runs this pass in `src/gobby/hooks/inbox.py:496-730` and classifies what is left in
//! `:806-842`. The hub's machine is the drain's own Gobby home `machine_id`, read at each pass,
//! never a caller's value or an envelope's. Hook envelopes reach a recorded
//! [`ReplayDispatch`] and delivery receipts a recorded [`ReceiptAck`], so every row can count
//! the calls that did not happen. The rows seed Python-shaped rows (D19) and fail when no test
//! database URL is set.
//!
//! Native differences pinned here: a consumed receipt is not counted in `replayed` (Python
//! adds one), and a session known on another machine, or one that leaves the hub after it
//! matched, is retained before any dispatch.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(unix)]
use std::{collections::HashSet, os::unix::fs::MetadataExt};

use gobby_core::{
    hook_ledger::Ledger,
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
};
#[cfg(unix)]
use gobby_core::{postgres_pool::TransactionError, recovery_step::DrainFields};
#[cfg(unix)]
use gobby_daemon::hook_inbox_drain::CheckedSession;
use gobby_daemon::{
    hook_inbox_drain::{DispatchOutcome, HubInboxDrain, ReplayBinding, ReplayDispatch},
    hook_receipt_ack::{ReceiptAck, ReceiptAckOutcome},
};
#[cfg(unix)]
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

const USER: &str = "00000000-0000-4000-8000-00000000f001";
const HUB: &str = "00000000-0000-4000-8000-00000000f101";
const FOREIGN: &str = "00000000-0000-4000-8000-00000000f102";
const PROJECT: &str = "00000000-0000-4000-8000-00000000f201";
/// An active session on the hub.
const LOCAL: &str = "00000000-0000-4000-8000-00000000f301";
/// A second active session on the hub.
const LOCAL_TWO: &str = "00000000-0000-4000-8000-00000000f302";
/// An active session on another machine.
const AWAY: &str = "00000000-0000-4000-8000-00000000f303";
/// An expired session on the hub.
const ENDED: &str = "00000000-0000-4000-8000-00000000f304";
/// A session id no row carries.
#[cfg(unix)]
const UNKNOWN: &str = "00000000-0000-4000-8000-00000000f3ff";
/// A Grok session on the hub whose stored delivery carries `CARRIER`.
const GROK: &str = "00000000-0000-4000-8000-00000000f305";
/// A Grok session on the hub whose stored delivery cannot be decoded.
const GROK_UNREADABLE: &str = "00000000-0000-4000-8000-00000000f306";
/// A Grok session on the hub with no stored delivery.
const GROK_EMPTY: &str = "00000000-0000-4000-8000-00000000f307";
/// Another machine's session, added by the row that needs it.
#[cfg(unix)]
const COLLIDING: &str = "00000000-0000-4000-8000-00000000f308";
#[cfg(unix)]
const COLLIDING_PROJECT: &str = "00000000-0000-4000-8000-00000000f202";
/// The residue envelope a stored Grok delivery carries.
const CARRIER: &str = "n-1767225600000-grok-carrier";
const RECEIPT: &str = "00000000-0000-4000-8000-00000000f401";
const CAPABILITY: &str = "hook-response.v1";
/// Filenames at this timestamp predate the horizon: restart residue.
const RESIDUE_MS: i64 = 1_767_225_600_000;
const HORIZON_MS: i64 = RESIDUE_MS + 60_000;
/// Filenames at this timestamp are at or after the horizon: live.
const LIVE_MS: i64 = HORIZON_MS + 1;

struct Hub {
    pool: Arc<Pool>,
    _client: postgres::Client,
    _run: RunDatabase,
}

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture UUID")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
}

fn settings() -> PoolSettings {
    PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-hook-inbox-drain-test".into(),
        acquire_timeout: Duration::from_secs(5),
    }
}

fn hub() -> Option<Hub> {
    let run = crate::fixture_database::ready_database()?;
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let pool = Arc::new(Pool::build(run.url(), settings()).expect("a pool"));
    let delivery = json!({
        "envelope_id": CARRIER,
        "components": [{"id": "synthetic-component", "text": "synthetic", "message_ids": []}],
    })
    .to_string();
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{USER}', 'inbox-drain@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) VALUES \
                 ('{HUB}', 'synthetic-hub', '{USER}'), \
                 ('{FOREIGN}', 'synthetic-foreign', '{USER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'inbox-drain-synthetic'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{LOCAL}', 'ext-local', '{HUB}', 'claude', '{PROJECT}', 'active', 1), \
                 ('{LOCAL_TWO}', 'ext-local-two', '{HUB}', 'claude', '{PROJECT}', 'active', 2), \
                 ('{AWAY}', 'ext-away', '{FOREIGN}', 'claude', '{PROJECT}', 'active', 3), \
                 ('{ENDED}', 'ext-ended', '{HUB}', 'claude', '{PROJECT}', 'expired', 4), \
                 ('{GROK}', 'ext-grok', '{HUB}', 'grok', '{PROJECT}', 'active', 5), \
                 ('{GROK_UNREADABLE}', 'ext-grok-unreadable', '{HUB}', 'grok', '{PROJECT}', \
                  'active', 6), \
                 ('{GROK_EMPTY}', 'ext-grok-empty', '{HUB}', 'grok', '{PROJECT}', 'active', 7); \
             INSERT INTO session_variables (session_id, variables) VALUES \
                 ('{GROK}', jsonb_build_object('grok_pending_delivery', '{delivery}'::jsonb)), \
                 ('{GROK_UNREADABLE}', \
                  jsonb_build_object('grok_pending_delivery', 'synthetic-unreadable'));"
        ))
        .expect("seed the hub rows");
    Some(Hub {
        pool,
        _client: client,
        _run: run,
    })
}

/// A capable hook envelope for `session`, enqueued before any turn start.
fn hook(session: &str) -> Value {
    json!({
        "schema_version": 1,
        "source": "claude",
        "hook_type": "SessionStart",
        "response_capability": CAPABILITY,
        "headers": {"X-Gobby-Session-Id": session},
        "enqueued_at": "2026-01-01T00:00:00+00:00",
        "input_data": {"machine_id": HUB},
    })
}

/// A capable Grok stop envelope for `session`.
#[cfg(unix)]
fn grok(session: &str) -> Value {
    let mut envelope = hook(session);
    envelope["source"] = json!("grok");
    envelope["hook_type"] = json!("stop");
    envelope
}

/// Sets a file's modification time `seconds` before now.
#[cfg(unix)]
fn age(path: &Path, seconds: u64) {
    let time = std::time::SystemTime::now() - Duration::from_secs(seconds);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn receipt(original: &str) -> Value {
    json!({
        "schema_version": 1,
        "kind": "delivery-receipt",
        "receipt_id": RECEIPT,
        "original_envelope_id": original,
        "delivery_generation": 1,
    })
}

fn residue_id(tag: &str) -> String {
    format!("n-{RESIDUE_MS}-{tag}")
}

fn live_id(tag: &str) -> String {
    format!("n-{LIVE_MS}-{tag}")
}

/// Answers each envelope from a script, `Settled` by default, and records every call.
#[derive(Default)]
struct Dispatches {
    script: HashMap<String, DispatchOutcome>,
    calls: Mutex<Vec<String>>,
    /// The binding each call was handed.
    bindings: Mutex<Vec<ReplayBinding>>,
    /// Bytes written over the dispatched envelope's path during the dispatch.
    replace_with: Option<(PathBuf, Vec<u8>)>,
}

impl ReplayDispatch for Dispatches {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        _envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        self.calls.lock().unwrap().push(envelope_id.to_owned());
        self.bindings.lock().unwrap().push(binding);
        if let Some((path, bytes)) = &self.replace_with {
            let staged = path.with_extension("replacement.tmp");
            fs::write(&staged, bytes).unwrap();
            fs::rename(staged, path).unwrap();
        }
        let outcome = self
            .script
            .get(envelope_id)
            .copied()
            .unwrap_or(DispatchOutcome::Settled);
        Box::pin(async move { outcome })
    }
}

type AckCall = (Uuid, Uuid, i32, String);

struct Acks {
    outcome: ReceiptAckOutcome,
    calls: Mutex<Vec<AckCall>>,
}

impl Acks {
    fn answering(outcome: ReceiptAckOutcome) -> Arc<Self> {
        Arc::new(Self {
            outcome,
            calls: Mutex::default(),
        })
    }
}

impl ReceiptAck for Acks {
    fn acknowledge<'a>(
        &'a self,
        hub_machine_id: Uuid,
        receipt_id: Uuid,
        delivery_generation: i32,
        ack_envelope_id: &'a str,
    ) -> BoxFut<'a, ReceiptAckOutcome> {
        self.calls.lock().unwrap().push((
            hub_machine_id,
            receipt_id,
            delivery_generation,
            ack_envelope_id.to_owned(),
        ));
        let outcome = self.outcome.clone();
        Box::pin(async move { outcome })
    }
}

struct Inbox {
    dir: tempfile::TempDir,
    /// The Gobby home the drain reads its machine id from; it names `HUB` unless a row
    /// changes it.
    home: tempfile::TempDir,
}

impl Inbox {
    fn new() -> Self {
        let inbox = Self {
            dir: tempfile::tempdir().expect("an inbox"),
            home: tempfile::tempdir().expect("a home"),
        };
        inbox.machine_id(Some(HUB));
        inbox
    }

    fn path(&self) -> PathBuf {
        self.dir.path().to_owned()
    }

    fn home(&self) -> PathBuf {
        self.home.path().to_owned()
    }

    /// Writes the home's `machine_id` file, or removes it.
    fn machine_id(&self, content: Option<&str>) {
        let path = self.home.path().join("machine_id");
        match content {
            Some(content) => fs::write(path, content).unwrap(),
            None => fs::remove_file(path).unwrap(),
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.path().join(format!("{id}.json"))
    }

    fn put(&self, id: &str, envelope: &Value) -> PathBuf {
        let path = self.file(id);
        fs::write(&path, serde_json::to_vec(envelope).unwrap()).unwrap();
        path
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(self.path())
    }

    /// Each quarantined envelope's recorded reason.
    #[cfg(unix)]
    fn quarantined(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.dir.path().join("quarantine")) else {
            return Vec::new();
        };
        let mut reasons: Vec<String> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.to_string_lossy().ends_with(".meta.json"))
            .map(|path| {
                let meta: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                meta["reason"].as_str().unwrap().to_owned()
            })
            .collect();
        reasons.sort();
        reasons
    }
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    fs::metadata(path).expect("the file is present").ino()
}

#[cfg(unix)]
struct Pass {
    fields: DrainFields,
    dispatched: Vec<String>,
    bindings: Vec<ReplayBinding>,
    acks: Vec<AckCall>,
}

#[cfg(unix)]
fn pass(
    runtime: &tokio::runtime::Runtime,
    pool: Arc<Pool>,
    inbox: &Inbox,
    dispatch: Dispatches,
    acks: Arc<Acks>,
) -> Pass {
    let dispatch = Arc::new(dispatch);
    let drain = HubInboxDrain::new(
        pool,
        inbox.home(),
        inbox.path(),
        dispatch.clone(),
        acks.clone(),
    );
    let fields = runtime
        .block_on(drain.drain_once(HORIZON_MS))
        .expect("the pass returns its fields");
    let dispatched = dispatch.calls.lock().unwrap().clone();
    let bindings = dispatch.bindings.lock().unwrap().clone();
    let acks = acks.calls.lock().unwrap().clone();
    Pass {
        fields,
        dispatched,
        bindings,
        acks,
    }
}

#[cfg(unix)]
fn no_acks() -> Arc<Acks> {
    Acks::answering(ReceiptAckOutcome::Failed)
}

#[cfg(unix)]
fn fields(replayed: u64, residue: u64, live: u64, receipts: u64) -> DrainFields {
    DrainFields {
        replayed,
        timed_out: false,
        unresolved_run_ids: Vec::new(),
        unresolved_session_ids: Vec::new(),
        residue_hook_count: residue,
        live_hook_count: live,
        receipt_count: receipts,
    }
}

fn processed(runtime: &tokio::runtime::Runtime, inbox: &Inbox, id: &str) -> bool {
    runtime
        .block_on(inbox.ledger().is_processed(id))
        .expect("read the ledger")
}

/// The recorded reason of each quarantined copy of `id`, counting only a copy whose payload
/// sits beside its `.meta.json`.
#[cfg(unix)]
fn quarantined_copies(inbox: &Inbox, id: &str) -> Vec<String> {
    let directory = inbox.path().join("quarantine");
    let Ok(entries) = fs::read_dir(&directory) else {
        return Vec::new();
    };
    let prefix = format!("{id}-");
    entries
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter_map(|name| Some(name.strip_suffix(".meta.json")?.to_owned()))
        .filter(|stem| stem.starts_with(&prefix) && directory.join(format!("{stem}.json")).exists())
        .map(|stem| {
            let meta = fs::read(directory.join(format!("{stem}.meta.json"))).unwrap();
            let meta: Value = serde_json::from_slice(&meta).unwrap();
            meta["reason"].as_str().expect("a reason").to_owned()
        })
        .collect()
}

#[cfg(unix)]
fn marker(runtime: &tokio::runtime::Runtime, inbox: &Inbox, id: &str) -> Option<Value> {
    runtime
        .block_on(inbox.ledger().marker(id))
        .expect("read the marker")
}

#[cfg(unix)]
#[test]
fn settled_residue_is_marked_processed_unlinked_and_counted() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("settled");
    let path = inbox.put(&id, &hook(LOCAL));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass.dispatched, vec![id.clone()]);
    assert!(!path.exists(), "a settled envelope is unlinked");
    assert!(processed(&runtime, &inbox, &id));
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

#[cfg(unix)]
#[test]
fn live_envelope_and_its_marker_stay_untouched_before_any_decision() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = live_id("live");
    let path = inbox.put(&id, &hook(LOCAL));
    let before = inode(&path);
    // A processed marker would make the decision unlink; the horizon must come first.
    runtime
        .block_on(
            inbox
                .ledger()
                .mark_processed(&id, None, Some("SessionStart")),
        )
        .unwrap();
    let marked = marker(&runtime, &inbox, &id);
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(inode(&path), before, "the live file stays in place");
    assert_eq!(
        marker(&runtime, &inbox, &id),
        marked,
        "its marker is untouched"
    );
    assert!(pass.dispatched.is_empty());
    assert_eq!(pass.fields, fields(0, 0, 1, 0));
}

#[cfg(unix)]
#[test]
fn processed_residue_is_unlinked_without_dispatch() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("processed");
    let path = inbox.put(&id, &hook(LOCAL));
    runtime
        .block_on(
            inbox
                .ledger()
                .mark_processed(&id, None, Some("SessionStart")),
        )
        .unwrap();
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(!path.exists());
    assert!(pass.dispatched.is_empty());
    assert_eq!(pass.fields, fields(0, 0, 0, 0));
}

/// The replay fence admits a session it finds on another machine, so the drain refuses it
/// itself, before the seam and before any marker write.
#[cfg(unix)]
#[test]
fn known_session_on_another_machine_is_quarantined_before_the_seam() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("away");
    let path = inbox.put(&id, &hook(AWAY));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(
        pass.dispatched.is_empty(),
        "no dispatch for another machine's session"
    );
    assert!(
        !path.exists(),
        "the conflicting envelope is removed from the inbox"
    );
    assert_eq!(inbox.quarantined(), vec!["replay_auth_rejected"]);
    assert_eq!(marker(&runtime, &inbox, &id), None, "no marker is written");
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// Authorized absence is distinct from a foreign identity: the ordinary decisions apply.
#[cfg(unix)]
#[test]
fn unknown_session_reaches_the_ordinary_dispatch() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("unknown");
    let path = inbox.put(&id, &hook(UNKNOWN));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass.dispatched, vec![id.clone()]);
    assert!(!path.exists());
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// The drain reads the hub's machine from its own Gobby home at each pass. When that read
/// fails, or names no UUID, the pass is refused before it touches the inbox: no dispatch, no
/// acknowledgment, no quarantine, no marker, and every file stays in place. The drain was
/// built while the machine id was readable.
#[cfg(unix)]
#[test]
fn an_unreadable_machine_id_refuses_the_pass_and_changes_nothing() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    for machine_id in [None, Some(" \n"), Some("not-a-machine")] {
        let inbox = Inbox::new();
        let id = residue_id("scope");
        let path = inbox.put(&id, &hook(LOCAL));
        let ack = residue_id("scope-ack");
        let ack_path = inbox.put(&ack, &receipt(&id));
        let (hook_inode, ack_inode) = (inode(&path), inode(&ack_path));
        let dispatch = Arc::new(Dispatches::default());
        let acks = Acks::answering(ReceiptAckOutcome::Committed {
            carrying_envelope_ids: Vec::new(),
        });
        let drain = HubInboxDrain::new(
            hub.pool.clone(),
            inbox.home(),
            inbox.path(),
            dispatch.clone(),
            acks.clone(),
        );
        inbox.machine_id(machine_id);
        let drained = runtime.block_on(drain.drain_once(HORIZON_MS));
        assert!(drained.is_err(), "{machine_id:?}: {drained:?}");
        assert!(dispatch.calls.lock().unwrap().is_empty(), "{machine_id:?}");
        assert!(acks.calls.lock().unwrap().is_empty(), "{machine_id:?}");
        assert!(inbox.quarantined().is_empty(), "{machine_id:?}");
        assert_eq!(inode(&path), hook_inode, "{machine_id:?}");
        assert_eq!(inode(&ack_path), ack_inode, "{machine_id:?}");
        assert_eq!(marker(&runtime, &inbox, &id), None, "{machine_id:?}");
    }
}

/// The hub's machine is the machine id exactly as its file holds it. An envelope admits only
/// when it names that same text, as `EpochScope::admit` compares identities with no verified
/// node identity: the uppercase form is admitted and bound to the hub, and the lowercase form
/// of the same UUID is refused as another machine.
#[cfg(unix)]
#[test]
fn the_hub_machine_is_the_machine_id_as_written() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let upper = HUB.to_ascii_uppercase();
    inbox.machine_id(Some(upper.as_str()));
    let admitted = residue_id("upper");
    let mut envelope = hook(LOCAL);
    envelope["input_data"]["machine_id"] = json!(upper);
    let admitted_path = inbox.put(&admitted, &envelope);
    let refused = residue_id("lower");
    let refused_path = inbox.put(&refused, &hook(LOCAL_TWO));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass.dispatched, vec![admitted]);
    assert_eq!(
        pass.bindings,
        vec![ReplayBinding {
            hub_machine: uuid(HUB),
            session: Some(CheckedSession {
                id: uuid(LOCAL),
                project_id: uuid(PROJECT),
            }),
        }]
    );
    assert!(!admitted_path.exists());
    assert!(!refused_path.exists());
    assert_eq!(inbox.quarantined(), vec!["hook_machine_mismatch"]);
}

/// A named session with no row is authorized absence: the hook replays unbound. Its provider
/// session id is never used to find a different row, which could bind another session.
/// Intended difference from the fence's provider-id lookup (coordinator f7013f78).
#[cfg(unix)]
#[test]
fn a_named_session_without_a_row_takes_no_provider_id_fallback() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("named-absent");
    let mut envelope = hook(UNKNOWN);
    envelope["input_data"]["session_id"] = json!("ext-local");
    let path = inbox.put(&id, &envelope);
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass.dispatched, vec![id]);
    assert_eq!(
        pass.bindings,
        vec![ReplayBinding {
            hub_machine: uuid(HUB),
            session: None,
        }],
        "no session is bound through the provider id"
    );
    assert!(!path.exists());
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// A capable hook that names its session only through the terminal context, which the replay
/// fence reads and the pending-delivery carrier lookup does not, so no read inside the replay
/// decision waits on the session's row.
#[cfg(unix)]
fn hook_by_context(session: &str) -> Value {
    let mut envelope = hook(session);
    envelope["headers"]
        .as_object_mut()
        .unwrap()
        .remove("X-Gobby-Session-Id");
    envelope["input_data"]["terminal_context"] = json!({"gobby_session_id": session});
    envelope
}

/// A session that matched on the hub and then leaves it is refused by the drain's own
/// admission recheck before the seam: the replay fence can still answer admissible. The move
/// is held uncommitted until the pass waits on that session's row, then committed. A second
/// hub session's envelope of the same shape, never moved, still dispatches.
#[cfg(unix)]
#[test]
fn session_leaving_the_hub_after_its_match_is_retained_before_the_seam() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("moved");
    let path = inbox.put(&id, &hook_by_context(LOCAL));
    let control = residue_id("stays");
    let control_path = inbox.put(&control, &hook_by_context(LOCAL_TWO));
    let before = inode(&path);
    let url = hub._run.url().to_owned();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (moving, moved) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn({
        let done = done.clone();
        move || {
            let mut holder = connect_readwrite_without_grant(&url).expect("connect the mover");
            let mut watcher = connect_readwrite_without_grant(&url).expect("connect the watcher");
            let mut transaction = holder.transaction().expect("begin");
            transaction
                .execute(
                    "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                    &[&uuid(FOREIGN), &uuid(LOCAL)],
                )
                .expect("move the session off the hub");
            moving.send(()).expect("the test waits for the move");
            let mut waited = false;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                waited = watcher
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity \
                         WHERE datname = current_database() AND wait_event_type = 'Lock' \
                           AND application_name = 'gobby-gdaemon-hook-inbox-drain-test'",
                        &[],
                    )
                    .expect("read waiting statements")
                    .get::<_, i64>(0)
                    > 0;
                // Each read is a round trip to the server, which paces the loop.
                if waited {
                    break;
                }
            }
            transaction.commit().expect("commit the move");
            waited
        }
    });
    /// Stops the mover however the pass ends, a panic included.
    struct Finished(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Finished {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    moved.recv().expect("the move is held");
    let finished = Finished(done);
    let first_pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    drop(finished);
    let waited = holder.join().expect("the mover");
    assert_eq!(
        first_pass.dispatched,
        vec![control],
        "only the session that stayed is dispatched"
    );
    assert!(!control_path.exists(), "the settled control is unlinked");
    assert!(waited, "the pass rechecked the session under its row lock");
    assert_eq!(inode(&path), before, "the envelope is retained in place");
    assert!(inbox.quarantined().is_empty());
    assert_eq!(marker(&runtime, &inbox, &id), None, "no marker is written");
    assert_eq!(first_pass.fields, fields(1, 1, 0, 0));

    connect_readwrite_without_grant(hub._run.url())
        .expect("connect the mover")
        .execute(
            "UPDATE sessions SET machine_id = $1 WHERE id = $2",
            &[&uuid(HUB), &uuid(LOCAL)],
        )
        .expect("return the original session to the hub");
    let fresh_pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(fresh_pass.dispatched, vec![id]);
    assert!(!path.exists());
    assert_eq!(fresh_pass.fields, fields(1, 0, 0, 0));
}

/// Moves the bound session off the hub after the drain's recheck, then admits through the
/// hook mutation fence with the binding it was handed, as the dispatch contract requires.
#[cfg(unix)]
struct MovesThenFences {
    pool: Arc<Pool>,
    bindings: Mutex<Vec<ReplayBinding>>,
    effects: Mutex<Vec<String>>,
}

#[cfg(unix)]
impl ReplayDispatch for MovesThenFences {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        _envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        Box::pin(async move {
            self.bindings.lock().unwrap().push(binding);
            let Some((session, scope)) = binding.mutation_scope() else {
                return DispatchOutcome::Failed;
            };
            self.pool
                .transaction::<_, TransactionError, _>(None, async |tx| {
                    tx.execute(
                        "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                        &[&uuid(FOREIGN), &session],
                    )
                    .await?;
                    Ok(())
                })
                .await
                .expect("move the session off the hub");
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&self.pool, &status, None, binding.hub_machine);
            match rows
                .backfill_terminal_context_in_scope(session, scope, None)
                .await
                .expect("the fence reads the session")
            {
                Some(_) => {
                    self.effects.lock().unwrap().push(envelope_id.to_owned());
                    DispatchOutcome::Settled
                }
                None => DispatchOutcome::BindingChanged,
            }
        })
    }
}

/// A session that leaves the hub after the drain's recheck and before dispatch admission is
/// refused by the hook mutation fence holding the binding the drain handed over: no effect,
/// and the envelope stays in place, unmarked.
#[cfg(unix)]
#[test]
fn session_leaving_the_hub_after_the_recheck_is_refused_at_dispatch_admission() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("moved-late");
    let path = inbox.put(&id, &hook(LOCAL));
    let before = inode(&path);
    let dispatch = Arc::new(MovesThenFences {
        pool: hub.pool.clone(),
        bindings: Mutex::default(),
        effects: Mutex::default(),
    });
    let drain = HubInboxDrain::new(
        hub.pool.clone(),
        inbox.home(),
        inbox.path(),
        dispatch.clone(),
        no_acks(),
    );
    let drained = runtime
        .block_on(drain.drain_once(HORIZON_MS))
        .expect("the pass returns its fields");
    assert_eq!(
        *dispatch.bindings.lock().unwrap(),
        vec![ReplayBinding {
            hub_machine: uuid(HUB),
            session: Some(CheckedSession {
                id: uuid(LOCAL),
                project_id: uuid(PROJECT),
            }),
        }],
        "the drain hands over the session it checked"
    );
    assert!(
        dispatch.effects.lock().unwrap().is_empty(),
        "the fence refuses before any effect"
    );
    assert_eq!(inode(&path), before, "the envelope is retained in place");
    assert_eq!(marker(&runtime, &inbox, &id), None, "no marker is written");
    assert_eq!(drained, fields(0, 1, 0, 0));
}

/// A receipt id that is not a UUID is kept in place without an acknowledgment: it is not
/// definitively settled, and Python's parser accepts any non-empty string.
#[cfg(unix)]
#[test]
fn receipt_id_that_is_not_a_uuid_is_retained_without_an_ack() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    for id in [residue_id("ack"), live_id("ack")] {
        let inbox = Inbox::new();
        let mut envelope = receipt("n-1-original");
        envelope["receipt_id"] = json!("synthetic-not-valid");
        let path = inbox.put(&id, &envelope);
        let before = inode(&path);
        let pass = pass(
            &runtime,
            hub.pool.clone(),
            &inbox,
            Dispatches::default(),
            Acks::answering(ReceiptAckOutcome::Committed {
                carrying_envelope_ids: Vec::new(),
            }),
        );
        assert!(pass.acks.is_empty(), "{id}");
        assert!(pass.dispatched.is_empty(), "{id}");
        assert_eq!(inode(&path), before, "{id}");
        assert!(inbox.quarantined().is_empty(), "{id}");
        assert!(!processed(&runtime, &inbox, &id), "{id}");
        assert_eq!(pass.fields, fields(0, 0, 0, 1), "{id}");
    }
}

#[cfg(unix)]
#[test]
fn terminal_session_envelope_is_quarantined_as_superseded() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let path = inbox.put(&residue_id("ended"), &hook(ENDED));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass.dispatched.is_empty());
    assert!(!path.exists());
    assert_eq!(inbox.quarantined(), vec!["superseded_hook"]);
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// Collects what the test thread logs; `block_on` runs a pass on that thread.
#[cfg(unix)]
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

#[cfg(unix)]
impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// #27453 (FAIL at RED, where an archived hook logs nothing). A hook archived as superseded logs
/// one line with its event type and age, and nothing else of its envelope; the next pass logs none.
#[cfg(unix)]
#[test]
fn an_archived_hook_logs_its_event_type_and_age_once() {
    const TEXT: &str = "queued hook archived as superseded";
    let Some(hub) = hub() else { return };
    // The drain spawns its pass, and only the test thread's log is collected.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for (hook_type, event_type) in [
        ("post-tool-use", "after_tool"),
        ("synthetic-unlisted", "unlisted"),
    ] {
        let inbox = Inbox::new();
        let mut envelope = hook(ENDED);
        envelope["hook_type"] = json!(hook_type);
        envelope["input_data"]["session_id"] = json!("synthetic-session");
        envelope["input_data"]["cwd"] = json!("/synthetic/path");
        envelope["input_data"]["tool_input"] = json!({"command": "synthetic command"});
        let path = inbox.put(&residue_id("synthetic"), &envelope);
        age(&path, 90);

        for expected in [1, 0] {
            pass(
                &runtime,
                hub.pool.clone(),
                &inbox,
                Dispatches::default(),
                no_acks(),
            );
            assert_eq!(inbox.quarantined(), vec!["superseded_hook"], "{hook_type}");
            let text = String::from_utf8(std::mem::take(&mut *logs.0.lock().unwrap())).unwrap();
            let lines: Vec<_> = text.lines().filter(|line| line.contains(TEXT)).collect();
            assert_eq!(lines.len(), expected, "{hook_type}: {text}");
            let Some(line) = lines.first() else { continue };
            assert!(line.contains("WARN"), "{line}");
            assert!(
                line.contains(&format!("event_type=\"{event_type}\"")),
                "{line}"
            );
            let age_s: u64 = line
                .split_whitespace()
                .find_map(|word| word.strip_prefix("age_s="))
                .expect("an age")
                .parse()
                .expect("whole seconds");
            assert!((90..600).contains(&age_s), "{line}");
            for private in ["synthetic", ENDED, HUB] {
                assert!(!line.contains(private), "{private} in {line}");
            }
        }
    }
}

/// #27453 (FAIL at RED, where both are silent). A queued tool decision that is dropped, and a hook
/// quarantined because its client is too old, each log one line with the event type and age alone.
#[cfg(unix)]
#[test]
fn a_dropped_decision_and_a_below_floor_hook_each_log_one_line() {
    let Some(hub) = hub() else { return };
    // The drain spawns its pass, and only the test thread's log is collected.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for (hook_type, event_type, capable, message) in [
        (
            "pre-tool-use",
            "before_tool",
            true,
            "queued tool decision dropped as expired",
        ),
        (
            "post-tool-use",
            "after_tool",
            false,
            "queued hook quarantined below the response floor",
        ),
    ] {
        let inbox = Inbox::new();
        let mut envelope = hook(LOCAL);
        envelope["hook_type"] = json!(hook_type);
        envelope["input_data"]["cwd"] = json!("/synthetic/path");
        envelope["input_data"]["tool_input"] = json!({"command": "synthetic command"});
        if !capable {
            envelope
                .as_object_mut()
                .unwrap()
                .remove("response_capability");
        }
        let path = inbox.put(&residue_id("synthetic"), &envelope);
        age(&path, 90);
        let pass = pass(
            &runtime,
            hub.pool.clone(),
            &inbox,
            Dispatches::default(),
            no_acks(),
        );
        assert!(pass.dispatched.is_empty(), "{hook_type}");
        assert!(!path.exists(), "{hook_type}");
        let text = String::from_utf8(std::mem::take(&mut *logs.0.lock().unwrap())).unwrap();
        let lines: Vec<_> = text.lines().filter(|line| line.contains(message)).collect();
        assert_eq!(lines.len(), 1, "{hook_type}: {text}");
        assert!(lines[0].contains("WARN"), "{text}");
        assert!(
            lines[0].contains(&format!("event_type=\"{event_type}\"")),
            "{text}"
        );
        assert!(lines[0].contains("age_s="), "{text}");
        for private in ["synthetic", LOCAL, HUB] {
            assert!(!lines[0].contains(private), "{private} in {text}");
        }
    }
}

#[cfg(unix)]
#[test]
fn below_floor_envelope_releases_its_claim_and_is_quarantined() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("below");
    let mut envelope = hook(LOCAL);
    envelope
        .as_object_mut()
        .unwrap()
        .remove("response_capability");
    let path = inbox.put(&id, &envelope);
    assert!(
        runtime
            .block_on(inbox.ledger().claim(&id))
            .unwrap()
            .is_some()
    );
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass.dispatched.is_empty());
    assert!(!path.exists());
    assert_eq!(
        marker(&runtime, &inbox, &id),
        None,
        "the processing claim is released"
    );
    assert_eq!(inbox.quarantined(), vec!["below_floor_response_capability"]);
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// Each dispatch answer and what the pass does with the file.
#[cfg(unix)]
#[test]
fn dispatch_answers_retain_or_quarantine() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let cases = [
        (DispatchOutcome::Duplicate, true, None, 0, 1),
        (DispatchOutcome::Failed, true, None, 0, 1),
        (
            DispatchOutcome::AuthRejected,
            false,
            Some("replay_auth_rejected"),
            1,
            0,
        ),
        (
            DispatchOutcome::MachineMismatch,
            false,
            Some("hook_machine_mismatch"),
            1,
            0,
        ),
    ];
    for (outcome, kept, reason, replayed, residue) in cases {
        let inbox = Inbox::new();
        let id = residue_id("answer");
        let path = inbox.put(&id, &hook(LOCAL));
        let dispatch = Dispatches {
            script: HashMap::from([(id.clone(), outcome)]),
            ..Dispatches::default()
        };
        let pass = pass(&runtime, hub.pool.clone(), &inbox, dispatch, no_acks());
        assert_eq!(pass.dispatched, vec![id.clone()], "{outcome:?}");
        assert_eq!(path.exists(), kept, "{outcome:?}");
        assert!(
            !processed(&runtime, &inbox, &id),
            "{outcome:?} marks nothing"
        );
        let expected: Vec<&str> = reason.into_iter().collect();
        assert_eq!(inbox.quarantined(), expected, "{outcome:?}");
        assert_eq!(pass.fields, fields(replayed, residue, 0, 0), "{outcome:?}");
    }
}

#[cfg(unix)]
#[test]
fn auth_rejection_releases_the_processing_claim() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("auth");
    inbox.put(&id, &hook(LOCAL));
    let dispatch = Dispatches {
        script: HashMap::from([(id.clone(), DispatchOutcome::AuthRejected)]),
        ..Dispatches::default()
    };
    pass(&runtime, hub.pool.clone(), &inbox, dispatch, no_acks());
    assert_eq!(marker(&runtime, &inbox, &id), None);
}

/// An admission timeout holds the session, so its later envelopes wait for the next pass,
/// while another session's envelope still runs.
#[cfg(unix)]
#[test]
fn adapter_timeout_skips_the_sessions_later_envelopes_this_pass() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (first, second, other) = (
        residue_id("a-first"),
        residue_id("b-second"),
        residue_id("c-other"),
    );
    let first_path = inbox.put(&first, &hook(LOCAL));
    let second_path = inbox.put(&second, &hook(LOCAL));
    inbox.put(&other, &hook(LOCAL_TWO));
    // Drain order is modification time, then name.
    for (offset, path) in [&first_path, &second_path, &inbox.file(&other)]
        .into_iter()
        .enumerate()
    {
        let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + offset as u64);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }
    let dispatch = Dispatches {
        script: HashMap::from([(first.clone(), DispatchOutcome::AdapterTimeout)]),
        ..Dispatches::default()
    };
    let pass = pass(&runtime, hub.pool.clone(), &inbox, dispatch, no_acks());
    assert_eq!(pass.dispatched, vec![first, other]);
    assert!(first_path.exists() && second_path.exists());
    assert_eq!(pass.fields, fields(1, 2, 0, 0));
}

/// A producer that replaces the file after the decision keeps its replacement.
#[cfg(unix)]
#[test]
fn replacement_during_dispatch_is_preserved() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("replaced");
    let path = inbox.put(&id, &hook(LOCAL));
    let replacement = serde_json::to_vec(&receipt("n-1-original")).unwrap();
    let dispatch = Dispatches {
        replace_with: Some((path.clone(), replacement.clone())),
        ..Dispatches::default()
    };
    let pass = pass(&runtime, hub.pool.clone(), &inbox, dispatch, no_acks());
    assert_eq!(pass.dispatched, vec![id.clone()]);
    assert_eq!(
        fs::read(&path).unwrap(),
        replacement,
        "the replacement stays"
    );
    // As in Python (inbox.py:671-690): the hook ran, so its id is marked and counted; only the
    // unlink is refused, by identity. The replacement is classified once, and no ack is called
    // for it in this pass.
    assert!(processed(&runtime, &inbox, &id));
    assert!(pass.acks.is_empty());
    assert_eq!(pass.fields, fields(1, 0, 0, 1));
}

/// A residue envelope whose processing claim is current belongs to its live owner.
#[cfg(unix)]
#[test]
fn currently_claimed_residue_is_never_dispatched() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("claimed");
    let path = inbox.put(&id, &hook(LOCAL));
    let before = inode(&path);
    assert!(
        runtime
            .block_on(inbox.ledger().claim(&id))
            .unwrap()
            .is_some()
    );
    let claimed = marker(&runtime, &inbox, &id);
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass.dispatched.is_empty());
    assert_eq!(inode(&path), before);
    assert_eq!(
        marker(&runtime, &inbox, &id),
        claimed,
        "the owner's marker is untouched"
    );
    assert_eq!(pass.fields, fields(0, 1, 0, 0));
}

/// The envelope must name the hub's machine, as the hook route requires
/// (`servers/routes/mcp/hooks.py:160-170`); the drain refuses it before any dispatch.
#[cfg(unix)]
#[test]
fn envelope_naming_another_machine_or_none_is_quarantined_without_dispatch() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    for stamped in [json!({"machine_id": FOREIGN}), json!({})] {
        let inbox = Inbox::new();
        let id = residue_id("forged");
        let mut envelope = hook(LOCAL);
        envelope["input_data"] = stamped.clone();
        let path = inbox.put(&id, &envelope);
        let pass = pass(
            &runtime,
            hub.pool.clone(),
            &inbox,
            Dispatches::default(),
            no_acks(),
        );
        assert!(pass.dispatched.is_empty(), "{stamped}");
        assert!(!path.exists(), "{stamped}");
        assert_eq!(
            inbox.quarantined(),
            vec!["hook_machine_mismatch"],
            "{stamped}"
        );
        assert_eq!(marker(&runtime, &inbox, &id), None, "{stamped}");
        assert_eq!(pass.fields, fields(1, 0, 0, 0), "{stamped}");
    }
}

/// The local admission check gates dispatch only: a processed envelope of a session on
/// another machine is still unlinked, with no dispatch.
#[cfg(unix)]
#[test]
fn processed_envelope_of_another_machines_session_is_unlinked() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("away-processed");
    let path = inbox.put(&id, &hook(AWAY));
    runtime
        .block_on(
            inbox
                .ledger()
                .mark_processed(&id, None, Some("SessionStart")),
        )
        .unwrap();
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass.dispatched.is_empty());
    assert!(!path.exists());
    assert_eq!(pass.fields, fields(0, 0, 0, 0));
}

/// The carrier is read through the scoped pending-delivery decision.
#[cfg(unix)]
#[test]
fn grok_carrier_decisions() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    // Under the retention window the carrier is retained.
    let inbox = Inbox::new();
    let path = inbox.put(CARRIER, &grok(GROK));
    let pass_fresh = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass_fresh.dispatched.is_empty());
    assert!(path.exists());
    assert_eq!(marker(&runtime, &inbox, CARRIER), None);
    assert_eq!(pass_fresh.fields, fields(0, 1, 0, 0));
    // An undecodable carrier retains, with no fallback to the ordinary decisions.
    let inbox = Inbox::new();
    let path = inbox.put(CARRIER, &grok(GROK_UNREADABLE));
    runtime
        .block_on(inbox.ledger().mark_processed(CARRIER, None, Some("stop")))
        .unwrap();
    let pass_unreadable = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass_unreadable.dispatched.is_empty());
    assert!(
        path.exists(),
        "a failed carrier lookup retains even a processed envelope"
    );
    assert_eq!(pass_unreadable.fields, fields(0, 1, 0, 0));
    // A session with no carrier falls through to the ordinary decisions.
    let inbox = Inbox::new();
    let path = inbox.put(CARRIER, &grok(GROK_EMPTY));
    let pass_missing = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass_missing.dispatched, vec![CARRIER.to_owned()]);
    assert!(!path.exists());
    assert_eq!(pass_missing.fields, fields(1, 0, 0, 0));
    // A conflicting project cannot requeue this carrier, even past the retention window.
    let inbox = Inbox::new();
    let mut foreign = grok(GROK);
    foreign["headers"]["X-Gobby-Project-Id"] = json!(uuid(FOREIGN));
    let path = inbox.put(CARRIER, &foreign);
    age(&path, 7_200);
    let rejected = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(rejected.dispatched.is_empty());
    assert!(!path.exists());
    assert_eq!(inbox.quarantined(), vec!["replay_auth_rejected"]);
    assert_eq!(marker(&runtime, &inbox, CARRIER), None);

    // Past the retention window the admitted carrier is requeued: the file and its marker go.
    let inbox = Inbox::new();
    let path = inbox.put(CARRIER, &grok(GROK));
    age(&path, 7_200);
    runtime
        .block_on(inbox.ledger().mark_processed(CARRIER, None, Some("stop")))
        .unwrap();
    let pass_requeued = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass_requeued.dispatched.is_empty());
    assert!(!path.exists());
    assert_eq!(
        marker(&runtime, &inbox, CARRIER),
        None,
        "the marker is removed"
    );
    assert_eq!(pass_requeued.fields, fields(0, 0, 0, 0));
}

/// A filename without a timestamp is residue (inbox.py:790-803).
#[cfg(unix)]
#[test]
fn filename_without_a_timestamp_is_residue() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let path = inbox.put("hook-plain", &hook(LOCAL));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass.dispatched, vec!["hook-plain".to_owned()]);
    assert!(!path.exists());
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// An envelope that cannot be read as a supported hook or receipt is quarantined, as Python's
/// `load_envelope` does, before any decision or call, live or not.
#[cfg(unix)]
#[test]
fn invalid_envelope_is_quarantined_without_a_call() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let mut wrong_version = hook(LOCAL);
    wrong_version["schema_version"] = json!(2);
    let mut no_hook_type = hook(LOCAL);
    no_hook_type.as_object_mut().unwrap().remove("hook_type");
    let mut no_source = hook(LOCAL);
    no_source.as_object_mut().unwrap().remove("source");
    let mut no_receipt_id = receipt("n-1-original");
    no_receipt_id.as_object_mut().unwrap().remove("receipt_id");
    let mut generation_zero = receipt("n-1-original");
    generation_zero["delivery_generation"] = json!(0);
    let mut generation_text = receipt("n-1-original");
    generation_text["delivery_generation"] = json!("synthetic-not-valid");
    let cases: Vec<(&str, Option<Value>, &str)> = vec![
        ("bytes", None, "invalid_json"),
        ("array", Some(json!([hook(LOCAL)])), "invalid_envelope"),
        ("version", Some(wrong_version), "invalid_envelope"),
        ("hook-type", Some(no_hook_type), "invalid_envelope"),
        ("source", Some(no_source), "invalid_envelope"),
        ("no-receipt-id", Some(no_receipt_id), "invalid_envelope"),
        ("generation", Some(generation_zero), "invalid_envelope"),
        ("generation-text", Some(generation_text), "invalid_envelope"),
    ];
    for (tag, envelope, reason) in cases {
        for id in [residue_id(tag), live_id(tag)] {
            let inbox = Inbox::new();
            let path = match &envelope {
                Some(envelope) => inbox.put(&id, envelope),
                None => {
                    let path = inbox.file(&id);
                    fs::write(&path, b"{synthetic-not-json").unwrap();
                    path
                }
            };
            let pass = pass(
                &runtime,
                hub.pool.clone(),
                &inbox,
                Dispatches::default(),
                Acks::answering(ReceiptAckOutcome::Committed {
                    carrying_envelope_ids: Vec::new(),
                }),
            );
            assert!(pass.dispatched.is_empty(), "{id}");
            assert!(pass.acks.is_empty(), "{id}");
            assert!(!path.exists(), "{id}");
            assert_eq!(inbox.quarantined(), vec![reason.to_owned()], "{id}");
            assert!(!processed(&runtime, &inbox, &id), "{id}");
            assert_eq!(pass.fields, fields(0, 0, 0, 0), "{id}");
        }
    }
}

/// An ack an earlier daemon claimed (`<ack>.json.<owner>.claimed.tmp`, Python's form) and never
/// acknowledged goes back to its public name and is consumed in the same pass. A newer file
/// already at the public name is kept, and the stranded claim is dropped.
#[cfg(unix)]
#[test]
fn stranded_receipt_claim_is_restored_and_consumed() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let owner = "0123456789abcdef0123456789abcdef";
    let inbox = Inbox::new();
    let public = inbox.file(&live_id("ack"));
    let claimed = inbox
        .path()
        .join(format!("{}.json.{owner}.claimed.tmp", live_id("ack")));
    fs::write(
        &claimed,
        serde_json::to_vec(&receipt("n-1-original")).unwrap(),
    )
    .unwrap();
    let restored = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        Acks::answering(ReceiptAckOutcome::Committed {
            carrying_envelope_ids: Vec::new(),
        }),
    );
    assert_eq!(
        restored.acks,
        vec![(uuid(HUB), uuid(RECEIPT), 1, live_id("ack"))]
    );
    assert!(!claimed.exists());
    assert!(!public.exists());
    assert!(processed(&runtime, &inbox, &live_id("ack")));
    assert_eq!(restored.fields, fields(0, 0, 0, 0));

    let inbox = Inbox::new();
    let newer = inbox.put(&live_id("ack"), &receipt("n-2-newer"));
    let newer_inode = inode(&newer);
    let claimed = inbox
        .path()
        .join(format!("{}.json.{owner}.claimed.tmp", live_id("ack")));
    fs::write(
        &claimed,
        serde_json::to_vec(&receipt("n-1-original")).unwrap(),
    )
    .unwrap();
    let kept = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(!claimed.exists());
    assert_eq!(inode(&newer), newer_inode);
    assert_eq!(kept.acks.len(), 1);
    assert_eq!(kept.fields, fields(0, 0, 0, 1));
}

/// Another owner holding the inbox's drain lock (`.drain.lock`, the node drain's) makes this
/// pass change nothing; it still reports what remains, so the barrier keeps waiting.
#[cfg(unix)]
#[test]
fn held_drain_lock_changes_nothing_and_reports_what_remains() {
    use std::os::fd::AsRawFd;
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let residue = inbox.put(&residue_id("held"), &hook(LOCAL));
    let live = inbox.put(&live_id("held"), &hook(LOCAL_TWO));
    let ack = inbox.put(&live_id("ack"), &receipt("n-1-original"));
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.path().join(".drain.lock"))
        .unwrap();
    // SAFETY: the descriptor stays open, and the lock held, until the pass returns.
    let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "the test holds the drain lock");
    let inodes = [inode(&residue), inode(&live), inode(&ack)];
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        Acks::answering(ReceiptAckOutcome::Committed {
            carrying_envelope_ids: Vec::new(),
        }),
    );
    drop(lock);
    assert!(pass.dispatched.is_empty());
    assert!(pass.acks.is_empty());
    assert_eq!(inodes, [inode(&residue), inode(&live), inode(&ack)]);
    assert!(!processed(&runtime, &inbox, &residue_id("held")));
    assert!(inbox.quarantined().is_empty());
    assert_eq!(pass.fields, fields(0, 1, 1, 1));
}

/// An unavailable hub fails the drain pass and leaves the envelope unmarked and undispatched.
#[cfg(unix)]
#[test]
fn storage_failure_retains_without_dispatch_or_marker() {
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("storage");
    let path = inbox.put(&id, &hook(LOCAL));
    let unreachable = Arc::new(
        Pool::build(
            "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
            PoolSettings {
                acquire_timeout: Duration::from_secs(1),
                ..settings()
            },
        )
        .expect("a lazy pool"),
    );
    let dispatch = Arc::new(Dispatches::default());
    let drain = HubInboxDrain::new(
        unreachable,
        inbox.home(),
        inbox.path(),
        dispatch.clone(),
        no_acks(),
    );
    let error = runtime
        .block_on(drain.drain_once(HORIZON_MS))
        .expect_err("the pass reports the unavailable hub");
    assert_eq!(
        error,
        gobby_core::family::lifecycle::HookError::Ordinary {
            message: "hub hook drain: the Gobby PostgreSQL hub is unavailable".into()
        }
    );
    assert!(dispatch.calls.lock().unwrap().is_empty());
    assert!(path.exists());
    assert_eq!(marker(&runtime, &inbox, &id), None);
    assert!(inbox.quarantined().is_empty());
}

/// Ruling 682211bb: what each acknowledgment outcome does with the receipt file. A refusal is
/// never marked, and it moves to quarantine so no later pass retries it (#27167).
#[cfg(unix)]
#[test]
fn receipt_outcomes_settle_retain_or_quarantine() {
    #[derive(Clone, Copy, PartialEq)]
    enum Fate {
        Consumed,
        Retained,
        Quarantined,
    }
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let carrier = residue_id("carrier");
    let cases = [
        (
            ReceiptAckOutcome::Committed {
                carrying_envelope_ids: vec![carrier.clone()],
            },
            Fate::Consumed,
            true,
        ),
        (ReceiptAckOutcome::Stale, Fate::Consumed, false),
        (ReceiptAckOutcome::Absent, Fate::Consumed, false),
        (ReceiptAckOutcome::Unknown, Fate::Retained, false),
        (ReceiptAckOutcome::Refused, Fate::Quarantined, false),
        (ReceiptAckOutcome::Failed, Fate::Retained, false),
    ];
    for (outcome, fate, carrier_marked) in cases {
        let kept = fate == Fate::Retained;
        let inbox = Inbox::new();
        let ack = live_id("ack");
        let path = inbox.put(&ack, &receipt(&carrier));
        let before = inode(&path);
        let acks = Acks::answering(outcome.clone());
        let pass = pass(
            &runtime,
            hub.pool.clone(),
            &inbox,
            Dispatches::default(),
            acks,
        );
        assert!(
            pass.dispatched.is_empty(),
            "{outcome:?}: a receipt never dispatches"
        );
        assert_eq!(
            pass.acks,
            vec![(uuid(HUB), uuid(RECEIPT), 1, ack.clone())],
            "{outcome:?}"
        );
        assert_eq!(path.exists(), kept, "{outcome:?}");
        if kept {
            assert_eq!(
                inode(&path),
                before,
                "{outcome:?}: the claim is restored in place"
            );
        }
        assert_eq!(
            processed(&runtime, &inbox, &ack),
            fate == Fate::Consumed,
            "{outcome:?}: only a consumed ack is marked"
        );
        let reasons: &[&str] = if fate == Fate::Quarantined {
            &["receipt_refused"]
        } else {
            &[]
        };
        assert_eq!(quarantined_copies(&inbox, &ack), reasons, "{outcome:?}");
        assert_eq!(
            processed(&runtime, &inbox, &carrier),
            carrier_marked,
            "{outcome:?}"
        );
        assert_eq!(
            pass.fields,
            fields(0, 0, 0, u64::from(kept)),
            "{outcome:?}: receipts are never replay progress"
        );
    }
}

/// Every retained file is classified once, after the pass.
#[cfg(unix)]
#[test]
fn remaining_files_are_classified_once() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let away = residue_id("away");
    inbox.put(&away, &hook(AWAY));
    inbox.put(&live_id("live"), &hook(LOCAL));
    inbox.put(&live_id("ack"), &receipt("n-1-original"));
    inbox.put(&residue_id("settled"), &hook(LOCAL));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        Acks::answering(ReceiptAckOutcome::Unknown),
    );
    let dispatched: HashSet<String> = pass.dispatched.into_iter().collect();
    assert_eq!(dispatched, HashSet::from([residue_id("settled")]));
    // A row owned by another machine is terminal: the away file is quarantined, not residue.
    assert_eq!(inbox.quarantined(), vec!["replay_auth_rejected"]);
    assert_eq!(pass.fields, fields(2, 0, 1, 1));
}

/// A capable hook that names its session only by its provider id.
#[cfg(unix)]
fn hook_by_provider_id(external_id: &str) -> Value {
    let mut envelope = hook(UNKNOWN);
    envelope["headers"] = json!({});
    envelope["input_data"]["session_id"] = json!(external_id);
    envelope
}

/// RED: a newer row of another machine, in another project, hides the hub's own session, so its
/// envelope is rejected as foreign.
#[cfg(unix)]
#[test]
fn provider_id_binds_the_hubs_session_behind_a_newer_foreign_row() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    runtime
        .block_on(async {
            hub.pool
                .get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO projects (id, name) \
                         VALUES ('{COLLIDING_PROJECT}', 'colliding-synthetic'); \
                     INSERT INTO sessions (id, external_id, machine_id, source, project_id, \
                                           status, updated_at) VALUES \
                         ('{COLLIDING}', 'ext-local', '{FOREIGN}', 'claude', \
                          '{COLLIDING_PROJECT}', 'active', now() + interval '1 minute');"
                ))
                .await?;
            anyhow::Ok(())
        })
        .expect("seed the colliding row");
    let inbox = Inbox::new();
    let id = residue_id("colliding");
    let path = inbox.put(&id, &hook_by_provider_id("ext-local"));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert_eq!(pass.dispatched, vec![id]);
    assert_eq!(
        pass.bindings,
        vec![ReplayBinding {
            hub_machine: uuid(HUB),
            session: Some(CheckedSession {
                id: uuid(LOCAL),
                project_id: uuid(PROJECT),
            }),
        }]
    );
    assert!(!path.exists());
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

/// Control: the hub's machine is a preference in the provider-id lookup. With only another
/// machine's row, the envelope is quarantined and never replayed unbound.
#[cfg(unix)]
#[test]
fn provider_id_of_another_machines_session_is_quarantined_before_the_seam() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("away-provider-id");
    let path = inbox.put(&id, &hook_by_provider_id("ext-away"));
    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );
    assert!(pass.dispatched.is_empty());
    assert!(
        !path.exists(),
        "the conflicting envelope is removed from the inbox"
    );
    assert_eq!(inbox.quarantined(), vec!["replay_auth_rejected"]);
    assert_eq!(marker(&runtime, &inbox, &id), None, "no marker is written");
    assert_eq!(pass.fields, fields(1, 0, 0, 0));
}

#[cfg(windows)]
#[test]
fn a_missing_drain_provider_preserves_the_inbox() -> anyhow::Result<()> {
    use gobby_core::family::lifecycle::HookError;

    let runtime = runtime();
    let inbox = Inbox::new();
    inbox.machine_id(None);
    let hook_id = residue_id("unsupported-provider");
    let receipt_id = live_id("unsupported-provider");
    let hook_path = inbox.put(&hook_id, &hook(LOCAL));
    let receipt_path = inbox.put(&receipt_id, &receipt(&hook_id));
    let snapshot = |directory: &Path| -> std::io::Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut files = fs::read_dir(directory)?
            .map(|entry| {
                let path = entry?.path();
                let bytes = fs::read(&path)?;
                Ok((path, bytes))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        files.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(files)
    };
    let before = snapshot(&inbox.path())?;
    assert_eq!(before.len(), 2);
    assert!(before.iter().any(|(path, _)| path == &hook_path));
    assert!(before.iter().any(|(path, _)| path == &receipt_path));

    // Building the pool is lazy. The unavailable provider must refuse before
    // touching the missing machine ID, a database, or any staged inbox file.
    let pool = Arc::new(gobby_daemon::native_pools::build_serve(
        "postgresql://127.0.0.1:9/unused",
    )?);
    let dispatch = Arc::new(Dispatches::default());
    let acks = Acks::answering(ReceiptAckOutcome::Committed {
        carrying_envelope_ids: vec![hook_id.clone()],
    });
    let drain = HubInboxDrain::new(
        pool,
        inbox.home(),
        inbox.path(),
        dispatch.clone(),
        acks.clone(),
    );
    let result = runtime.block_on(drain.drain_once(HORIZON_MS));
    assert!(matches!(result, Err(HookError::Ordinary { message })
        if message == "hub hook drain: hook spool drain requires POSIX file ownership and locking"));
    assert_eq!(snapshot(&inbox.path())?, before);
    assert!(dispatch.calls.lock().unwrap().is_empty());
    assert!(acks.calls.lock().unwrap().is_empty());
    assert!(!processed(&runtime, &inbox, &hook_id));
    assert!(!processed(&runtime, &inbox, &receipt_id));
    Ok(())
}

#[path = "hook_inbox_drain_barrier.rs"]
mod barrier;

#[path = "hook_inbox_drain_acks.rs"]
mod acks;

#[cfg(unix)]
#[path = "hook_inbox_drain_claimant.rs"]
mod claimant;
