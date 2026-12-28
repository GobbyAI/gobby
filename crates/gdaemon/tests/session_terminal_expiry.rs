//! Expiry's tracked kill under the exclusion boundary bind already takes, the terminals
//! row lock (`servers/routes/sessions/lifecycle.py:368-398`, `storage/terminals.py:468-529`).
//!
//! Under that lock expiry checks the holder and the host's identity of the slot, then
//! commits a bind-refusing `orphaned` fence before the first kill byte. A kill proven by
//! the host's `killed` field and a fresh inventory settles the fenced row `exited`; any
//! other outcome leaves the fence for the host health reconciliation. The host here is a
//! scripted gterm control peer behind a real `ControlClient`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::session_terminals::{ExpiryControl, ExpiryHost, SessionTerminals};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::terminal_kill::{ExpiryTerminal, expire_session};
use gobby_terminals::control::{ControlClient, ControlError, Snapshot};
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::repository::session_binding::{self, BindOutcome};
use gobby_terminals::repository::{RepositoryError, Terminal};
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects, TerminalHandle, TerminalLease,
};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;
use uuid::Uuid;

use super::fixture_database::migrated_database;

const PROJECT: Uuid = Uuid::from_u128(0x26354000_0000_4000_8000_000000000001);
const USER: Uuid = Uuid::from_u128(0x26354000_0000_4000_8000_000000000002);
const MACHINE: Uuid = Uuid::from_u128(0x26354000_0000_4000_8000_000000000003);
const HOLDER: Uuid = Uuid::from_u128(0x26354100_0000_4000_8000_000000000001);
const RIVAL: Uuid = Uuid::from_u128(0x26354100_0000_4000_8000_000000000002);
const RUN: Uuid = Uuid::from_u128(0x26354200_0000_4000_8000_000000000001);
const EPOCH: &str = "epoch-expiry";
const PGID: i64 = 4242;
const BORN: i64 = 1_700_000_000;
/// The host reports birth as an f64; the row keeps Python's integer seconds.
const HOST_BORN: f64 = 1_700_000_000.73;
/// Long enough to show a waiter is blocked, short enough for the suite.
const BLOCKED: Duration = Duration::from_millis(300);
const DEADLINE: Duration = Duration::from_secs(10);

fn database() -> anyhow::Result<(RunDatabase, postgres::Client)> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{USER}', 'terminal-expiry@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{MACHINE}', 'terminal-expiry', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'terminal-expiry');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
             session_type, status)
         VALUES ('{HOLDER}', 'external-holder', '{MACHINE}', 'claude', '{PROJECT}', 1,
                 'terminal', 'active'),
                ('{RIVAL}', 'external-rival', '{MACHINE}', 'claude', '{PROJECT}', 2,
                 'terminal', 'active');
         INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
             VALUES ('{RUN}', '{MACHINE}', '{HOLDER}', 'claude', 'fixture', 'running');"
    ))?;
    Ok((database, client))
}

fn pool(database: &RunDatabase, name: &str, size: usize) -> anyhow::Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: size,
            application_name: name.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

/// The slot name a terminal's fixture row and host entry share.
fn slot(terminal: Uuid) -> String {
    format!("ht-{}", terminal.as_u128() & 0xffff)
}

/// A native gobby row the way Python records a committed spawn
/// (`spawn_executor_runtime.py:380-392`).
fn live_terminal_sql(terminal: Uuid, session: Uuid, agent_run: Option<Uuid>) -> String {
    let slot = slot(terminal);
    let run = agent_run.map_or("NULL".to_owned(), |run| format!("'{run}'"));
    format!(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
             project_id, session_id, agent_run_id, locator, locator_key, host_epoch, process)
         VALUES ('{terminal}', 'native', 'gobby', 'live', 'spawn-{terminal}', '{MACHINE}',
             '{PROJECT}', '{session}', {run}, '{{\"host_terminal_id\": \"{slot}\"}}'::jsonb,
             'native:{EPOCH}:{slot}', '{EPOCH}',
             '{{\"host_terminal_id\": \"{slot}\", \"pgid\": {PGID}, \"start_time\": {BORN}}}'::jsonb);"
    )
}

fn pending_terminal_sql(terminal: Uuid, session: Uuid) -> String {
    format!(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
             project_id, session_id)
         VALUES ('{terminal}', 'native', 'gobby', 'pending', 'spawn-{terminal}', '{MACHINE}',
             '{PROJECT}', '{session}');"
    )
}

/// The host's inventory entry for a committed slot that matches the row.
fn entry(terminal: Uuid) -> Value {
    json!({
        "host_terminal_id": slot(terminal),
        "terminal_id": terminal,
        "spawn_key": format!("spawn-{terminal}"),
        "pgid": PGID,
        "start_time": HOST_BORN,
        "commit_state": "committed",
    })
}

/// What the scripted host answers to `kill`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kill {
    /// `killed: true`, and the slot leaves the inventory.
    Proven,
    /// `killed: true`, but the slot is still listed afterwards.
    StillListed,
    /// `killed: false`.
    NotKilled,
    /// The host's `kill_unproven` refusal.
    Unproven,
    /// The connection closes after the host reads the kill, with no reply.
    Dropped,
    /// `killed: true`, and the slot leaves, but the fresh inventory holds an entry with
    /// no slot id, so it cannot prove the terminal absent.
    MalformedAfter,
    /// `killed: true`, and the slot leaves, but the fresh inventory holds an entry whose
    /// slot and terminal ids are both empty, so nothing identifies it.
    BlankAfter,
}

/// A point where the host stops until the test releases it.
#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn hold(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

struct FakeHost {
    epoch: String,
    slots: Mutex<Vec<Value>>,
    kill: Kill,
    lists: AtomicUsize,
    kills: AtomicUsize,
    /// The row's state as a separate connection reads it when the kill arrives.
    state_at_kill: Mutex<Vec<String>>,
    observer: Arc<Pool>,
    terminal: Uuid,
    /// Holds the first `list` reply: expiry's identity read inside its transaction.
    list_gate: Option<Gate>,
    /// Holds the `kill` reply.
    kill_gate: Option<Gate>,
    /// The machine the host reports it runs on.
    machine: Uuid,
    opens: AtomicUsize,
    /// When set, each open tries the row lock without waiting and records whether it got it.
    probe_lock: bool,
    lock_free_at_open: Mutex<Vec<bool>>,
    /// When set, each open rebinds the row to this session before expiry takes its lock.
    rebind_at_open: Option<Uuid>,
}

impl FakeHost {
    fn new(observer: &Arc<Pool>, terminal: Uuid, kill: Kill) -> Self {
        Self {
            epoch: EPOCH.to_owned(),
            slots: Mutex::new(vec![entry(terminal)]),
            kill,
            lists: AtomicUsize::new(0),
            kills: AtomicUsize::new(0),
            state_at_kill: Mutex::new(Vec::new()),
            observer: Arc::clone(observer),
            terminal,
            list_gate: None,
            kill_gate: None,
            machine: MACHINE,
            opens: AtomicUsize::new(0),
            probe_lock: false,
            lock_free_at_open: Mutex::new(Vec::new()),
            rebind_at_open: None,
        }
    }

    /// Rebinds the row to `session` in one autocommit statement on a separate connection.
    async fn rebind(&self, session: Uuid) {
        let client = self.observer.get().await.expect("rebind connection");
        client
            .execute(
                "UPDATE terminals SET session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&self.terminal.to_string(), &session.to_string()],
            )
            .await
            .expect("rebind the row");
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn lock_free_at_open(&self) -> Vec<bool> {
        self.lock_free_at_open.lock().expect("probe lock").clone()
    }

    /// Whether another connection takes the row lock at once.
    async fn row_lock_is_free(&self) -> bool {
        // One autocommit statement: it takes the lock only for itself and releases it at once.
        let client = self.observer.get().await.expect("probe connection");
        client
            .query(
                "SELECT 1 FROM terminals WHERE id = $1::text::uuid FOR UPDATE NOWAIT",
                &[&self.terminal.to_string()],
            )
            .await
            .is_ok()
    }

    fn lists(&self) -> usize {
        self.lists.load(Ordering::SeqCst)
    }

    fn kills(&self) -> usize {
        self.kills.load(Ordering::SeqCst)
    }

    fn states_at_kill(&self) -> Vec<String> {
        self.state_at_kill.lock().expect("state lock").clone()
    }

    async fn serve(self: Arc<Self>, stream: DuplexStream) {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).expect("one JSON request a line");
            let mut reply = match request["method"].as_str() {
                Some("hello") => json!({
                    "ok": true,
                    "host_epoch": self.epoch,
                    "version": "0.1.0",
                    "protocol_version": 1,
                    "capabilities": [],
                }),
                Some("list") => {
                    if self.lists.fetch_add(1, Ordering::SeqCst) == 0
                        && let Some(gate) = &self.list_gate
                    {
                        gate.hold().await;
                    }
                    let terminals = self.slots.lock().expect("slot lock").clone();
                    json!({"ok": true, "epoch": self.epoch, "seq": 1, "terminals": terminals})
                }
                Some("kill") => {
                    self.kills.fetch_add(1, Ordering::SeqCst);
                    let state = row(&self.observer, self.terminal).await.0;
                    self.state_at_kill.lock().expect("state lock").push(state);
                    if let Some(gate) = &self.kill_gate {
                        gate.hold().await;
                    }
                    match self.kill {
                        Kill::Proven => {
                            self.slots.lock().expect("slot lock").clear();
                            json!({"ok": true, "killed": true})
                        }
                        Kill::StillListed => json!({"ok": true, "killed": true}),
                        Kill::NotKilled => json!({"ok": true, "killed": false}),
                        Kill::Unproven => json!({"ok": false, "error": "kill_unproven"}),
                        Kill::Dropped => return,
                        Kill::MalformedAfter => {
                            *self.slots.lock().expect("slot lock") =
                                vec![json!({"terminal_id": self.terminal, "pgid": PGID})];
                            json!({"ok": true, "killed": true})
                        }
                        Kill::BlankAfter => {
                            *self.slots.lock().expect("slot lock") = vec![
                                json!({"host_terminal_id": "", "terminal_id": "", "pgid": PGID}),
                            ];
                            json!({"ok": true, "killed": true})
                        }
                    }
                }
                other => panic!("the expiry host serves no {other:?}"),
            };
            reply["id"] = request["id"].clone();
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// Changes one field of the host's identity of the slot.
type Mismatch = fn(&mut FakeHost);

struct HostHandle(Arc<FakeHost>);

impl ExpiryHost for HostHandle {
    fn machine(&self) -> Uuid {
        self.0.machine
    }

    fn open(&self) -> BoxFut<'_, Result<Box<dyn ExpiryControl>, ControlError>> {
        Box::pin(async move {
            self.0.opens.fetch_add(1, Ordering::SeqCst);
            if self.0.probe_lock {
                let free = self.0.row_lock_is_free().await;
                self.0
                    .lock_free_at_open
                    .lock()
                    .expect("probe lock")
                    .push(free);
            }
            if let Some(session) = self.0.rebind_at_open {
                self.0.rebind(session).await;
            }
            let (client_side, host_side) = tokio::io::duplex(64 * 1024);
            tokio::spawn(Arc::clone(&self.0).serve(host_side));
            let mut client = ControlClient::new(client_side);
            client.hello("token").await?;
            Ok(Box::new(client) as Box<dyn ExpiryControl>)
        })
    }
}

fn terminals(pool: &Arc<Pool>, host: &Arc<FakeHost>) -> SessionTerminals {
    SessionTerminals::with_host(Arc::clone(pool), Arc::new(HostHandle(Arc::clone(host))))
}

/// The row's state and holder, read on its own connection.
async fn row(pool: &Pool, terminal: Uuid) -> (String, Option<Uuid>) {
    let client = pool.get().await.expect("observer connection");
    let row = client
        .query_one(
            "SELECT state, session_id::text FROM terminals WHERE id = $1::text::uuid",
            &[&terminal.to_string()],
        )
        .await
        .expect("the terminal row");
    let holder: Option<String> = row.get(1);
    (
        row.get(0),
        holder.map(|holder| holder.parse().expect("uuid holder")),
    )
}

/// The bind route's guarded rebind of `terminal` to `session` away from `previous`.
async fn bind(pool: &Pool, terminal: Uuid, session: Uuid, previous: Option<Uuid>) -> BindOutcome {
    pool.transaction(None, async |tx| -> Result<_, RepositoryError> {
        session_binding::bind_session(tx, terminal, session, PROJECT, previous).await
    })
    .await
    .expect("bind runs")
}

/// [`bind`] of `terminal` to `RIVAL` away from `HOLDER`, sending its backend's pid to
/// `pid` before the bind statement runs.
async fn bind_reporting(pool: &Pool, terminal: Uuid, pid: oneshot::Sender<i32>) -> BindOutcome {
    pool.transaction(None, async |tx| -> Result<_, RepositoryError> {
        let backend: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
        pid.send(backend).expect("the test awaits the backend pid");
        session_binding::bind_session(tx, terminal, RIVAL, PROJECT, Some(HOLDER)).await
    })
    .await
    .expect("bind runs")
}

/// Returns once the backend `waiter` names holds an ungranted lock in `pg_locks`, the lock
/// manager's own table: the only lock it can wait on is the row expiry holds. Each read is
/// its own statement on a separate connection, polled until `DEADLINE`.
async fn lock_waiter(pool: &Pool, waiter: oneshot::Receiver<i32>) {
    let pid = timeout(DEADLINE, waiter)
        .await
        .expect("the waiter reports its backend")
        .expect("the waiter's backend pid");
    let client = pool.get().await.expect("lock connection");
    timeout(DEADLINE, async {
        loop {
            let waiting: bool = client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid = $1 AND NOT granted)",
                    &[&pid],
                )
                .await
                .expect("lock read")
                .get(0);
            if waiting {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a waiter blocks on the held row");
}

/// Python's exit settlement CAS (`terminal_settlement.py:553-596`): live or orphaned
/// becomes exited. It sends its backend's pid to `pid` before the update runs.
async fn python_mark_exited(pool: &Pool, terminal: Uuid, pid: oneshot::Sender<i32>) -> u64 {
    let client = pool.get().await.expect("worker connection");
    let backend: i32 = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("worker backend")
        .get(0);
    pid.send(backend).expect("the test awaits the backend pid");
    client
        .execute(
            "UPDATE terminals SET state = 'exited', updated_at = now()
             WHERE id = $1::text::uuid AND state IN ('live', 'orphaned')",
            &[&terminal.to_string()],
        )
        .await
        .expect("mark exited runs")
}

/// A proven kill settles the fenced row exited, still bound to the expiring session,
/// and the fence was committed before the kill reached the host.
#[test]
fn expiry_kills_and_settles_the_bound_live_terminal() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000001);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let host = Arc::new(FakeHost::new(&other, TERMINAL, Kill::Proven));
        let killed = terminals(&daemon, &host)
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(matches!(killed, Ok(true)), "{killed:?}");
        assert_eq!(host.kills(), 1, "one kill");
        assert_eq!(
            host.states_at_kill(),
            vec!["orphaned"],
            "the fence precedes the kill"
        );
        assert_eq!(host.lists(), 2, "the identity read and the proof read");
        assert_eq!(
            row(&other, TERMINAL).await,
            ("exited".to_owned(), Some(HOLDER))
        );
        assert_eq!(
            bind(&other, TERMINAL, RIVAL, Some(HOLDER)).await,
            BindOutcome::Refused
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// The row guards refuse before any kill: another holder, a managed agent run's
/// terminal, a pending row. Each answers `Ok(false)` and leaves the row as it was.
#[test]
fn expiry_refuses_rows_the_session_does_not_hold_alone() -> anyhow::Result<()> {
    const REBOUND: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000011);
    const MANAGED: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000012);
    const PENDING: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000013);
    let (database, mut client) = database()?;
    client.batch_execute(&format!(
        "{}{}{}",
        live_terminal_sql(REBOUND, RIVAL, None),
        live_terminal_sql(MANAGED, HOLDER, Some(RUN)),
        pending_terminal_sql(PENDING, HOLDER),
    ))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        for (terminal, state, holder) in [
            (REBOUND, "live", RIVAL),
            (MANAGED, "live", HOLDER),
            (PENDING, "pending", HOLDER),
        ] {
            let host = Arc::new(FakeHost::new(&other, terminal, Kill::Proven));
            let killed = terminals(&daemon, &host)
                .terminate_tracked(HOLDER, terminal)
                .await;
            assert!(matches!(killed, Ok(false)), "{terminal}: {killed:?}");
            assert_eq!(host.kills(), 0, "{terminal}: no kill");
            assert_eq!(
                row(&other, terminal).await,
                (state.to_owned(), Some(holder)),
                "{terminal}: unchanged"
            );
        }
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// The host's identity of the slot must match the row on the one connection that would
/// kill it: epoch, terminal, process group, integer birth second and a committed spawn.
/// Any mismatch reads the inventory, sends no kill and leaves the row live.
#[test]
fn expiry_refuses_a_slot_whose_identity_differs() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000021);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    let mismatches: [(&str, Mismatch); 10] = [
        ("epoch", |host| host.epoch = "epoch-other".to_owned()),
        ("terminal", |host| {
            host.slots.get_mut().expect("slots")[0]["terminal_id"] = json!(Uuid::nil());
        }),
        ("pgid", |host| {
            host.slots.get_mut().expect("slots")[0]["pgid"] = json!(PGID + 1);
        }),
        ("birth", |host| {
            host.slots.get_mut().expect("slots")[0]["start_time"] = json!(HOST_BORN + 1.0);
        }),
        ("uncommitted", |host| {
            host.slots.get_mut().expect("slots")[0]["commit_state"] = json!("prepared");
        }),
        ("absent", |host| {
            host.slots.get_mut().expect("slots").clear()
        }),
        ("unreadable birth", |host| {
            host.slots.get_mut().expect("slots")[0]["start_time"] = json!("soon");
        }),
        ("ambiguous", |host| {
            let slots = host.slots.get_mut().expect("slots");
            let mut twin = slots[0].clone();
            twin["host_terminal_id"] = json!("slot-twin");
            slots.push(twin);
        }),
        ("unnamed entry", |host| {
            host.slots
                .get_mut()
                .expect("slots")
                .push(json!({"terminal_id": Uuid::nil(), "pgid": PGID + 1}));
        }),
        ("blank entry", |host| {
            host.slots
                .get_mut()
                .expect("slots")
                .push(json!({"host_terminal_id": "", "terminal_id": "", "pgid": PGID + 1}));
        }),
    ];
    runtime()?.block_on(async {
        for (name, mismatch) in &mismatches {
            let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
            mismatch(&mut host);
            let host = Arc::new(host);
            let killed = terminals(&daemon, &host)
                .terminate_tracked(HOLDER, TERMINAL)
                .await;
            assert!(matches!(killed, Ok(false)), "{name}: {killed:?}");
            assert_eq!(
                host.lists(),
                1,
                "{name}: the identity was read from the host"
            );
            assert_eq!(host.kills(), 0, "{name}: no kill");
            assert_eq!(
                row(&other, TERMINAL).await,
                ("live".to_owned(), Some(HOLDER)),
                "{name}: unchanged"
            );
        }
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A kill that reached the host but is not proven leaves the committed fence: the row
/// stays orphaned, bound to the expiring session, and no bind can take it. That covers
/// a `killed` reply whose slot is still listed, `killed: false`, the host's
/// `kill_unproven`, and a connection lost after the host accepted the kill.
#[test]
fn an_unproven_kill_leaves_the_fence() -> anyhow::Result<()> {
    let (database, mut client) = database()?;
    let cases = [
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_000000000031),
            Kill::StillListed,
        ),
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_000000000032),
            Kill::NotKilled,
        ),
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_000000000033),
            Kill::Unproven,
        ),
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_000000000034),
            Kill::Dropped,
        ),
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_000000000035),
            Kill::MalformedAfter,
        ),
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_000000000036),
            Kill::BlankAfter,
        ),
    ];
    for (terminal, _) in cases {
        client.batch_execute(&live_terminal_sql(terminal, HOLDER, None))?;
    }
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        for (terminal, kill) in cases {
            let host = Arc::new(FakeHost::new(&other, terminal, kill));
            let killed = timeout(
                DEADLINE,
                terminals(&daemon, &host).terminate_tracked(HOLDER, terminal),
            )
            .await
            .expect("expiry returns within its deadline");
            assert!(matches!(killed, Ok(false)), "{kill:?}: {killed:?}");
            assert_eq!(host.kills(), 1, "{kill:?}: one kill");
            assert_eq!(
                host.states_at_kill(),
                vec!["orphaned"],
                "{kill:?}: fenced first"
            );
            assert_eq!(
                row(&other, terminal).await,
                ("orphaned".to_owned(), Some(HOLDER)),
                "{kill:?}: the fence stands"
            );
            for (session, previous) in [(RIVAL, Some(HOLDER)), (HOLDER, None)] {
                assert_eq!(
                    bind(&other, terminal, session, previous).await,
                    BindOutcome::Refused,
                    "{kill:?}: no bind takes a fenced row"
                );
            }
        }
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A retried expiry still tracks the fenced row, so it refuses it with no second kill and
/// never reaches the untracked fallback that signals the recorded process.
#[test]
fn a_retried_expiry_tracks_and_refuses_the_fence() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000091);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let first = Arc::new(FakeHost::new(&other, TERMINAL, Kill::NotKilled));
        let killed = terminals(&daemon, &first)
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(matches!(killed, Ok(false)), "{killed:?}");
        assert_eq!(
            row(&other, TERMINAL).await,
            ("orphaned".to_owned(), Some(HOLDER))
        );

        let retry = Arc::new(FakeHost::new(&other, TERMINAL, Kill::Proven));
        let ports = terminals(&daemon, &retry);
        let tracked = ports.find_tracked(HOLDER).await;
        assert!(matches!(tracked, Ok(Some(TERMINAL))), "{tracked:?}");
        let killed = ports.terminate_tracked(HOLDER, TERMINAL).await;
        assert!(matches!(killed, Ok(false)), "{killed:?}");
        assert_eq!(retry.kills(), 0, "no second kill");
        assert_eq!(
            row(&other, TERMINAL).await,
            ("orphaned".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A durable birth with a fraction matches the host's birth exactly: another fraction in
/// the same second is a different process, refused with no kill, and the exact one kills.
#[test]
fn a_fractional_birth_matches_at_full_precision() -> anyhow::Result<()> {
    let (database, mut client) = database()?;
    let cases = [
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_0000000000a1),
            BORN as f64 + 0.25,
            false,
        ),
        (
            Uuid::from_u128(0x26354300_0000_4000_8000_0000000000a2),
            HOST_BORN,
            true,
        ),
    ];
    for (terminal, born, _) in cases {
        client.batch_execute(&live_terminal_sql(terminal, HOLDER, None))?;
        client.batch_execute(&format!(
            "UPDATE terminals SET process = jsonb_set(process, '{{start_time}}', '{born}'::jsonb)
             WHERE id = '{terminal}';"
        ))?;
    }
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        for (terminal, born, kills) in cases {
            let host = Arc::new(FakeHost::new(&other, terminal, Kill::Proven));
            let killed = terminals(&daemon, &host)
                .terminate_tracked(HOLDER, terminal)
                .await;
            assert!(
                matches!(killed, Ok(outcome) if outcome == kills),
                "{born}: {killed:?}"
            );
            assert_eq!(host.kills(), usize::from(kills), "{born}: kills");
            let state = if kills { "exited" } else { "live" };
            assert_eq!(
                row(&other, terminal).await,
                (state.to_owned(), Some(HOLDER)),
                "{born}: row"
            );
        }
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// Dropping the expiry caller while the host holds the kill keeps the committed fence:
/// the row is orphaned and refuses a bind whether or not the settlement ever runs.
#[test]
fn a_dropped_caller_keeps_the_fence() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000041);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.kill_gate = Some(Gate::default());
        let host = Arc::new(host);
        let ports = Arc::new(terminals(&daemon, &host));
        let caller = tokio::spawn({
            let ports = Arc::clone(&ports);
            async move { ports.terminate_tracked(HOLDER, TERMINAL).await }
        });
        let gate = host.kill_gate.as_ref().expect("kill gate");
        timeout(DEADLINE, gate.entered.notified())
            .await
            .expect("the kill reaches the host");
        caller.abort();
        assert!(caller.await.is_err_and(|error| error.is_cancelled()));
        assert_eq!(
            row(&other, TERMINAL).await,
            ("orphaned".to_owned(), Some(HOLDER))
        );
        assert_eq!(
            bind(&other, TERMINAL, RIVAL, Some(HOLDER)).await,
            BindOutcome::Refused
        );
        gate.release.notify_one();
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// When the fence cannot be committed, no kill is sent and the row stays live. The
/// failure is raised at COMMIT by a deferred trigger in this run's own database.
#[test]
fn a_failed_fence_commit_sends_no_kill() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000051);
    let (database, mut client) = database()?;
    client.batch_execute(&format!(
        "{}
         CREATE FUNCTION refuse_terminal_fence() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'synthetic fence commit failure'; END $$;
         CREATE CONSTRAINT TRIGGER refuse_terminal_fence AFTER UPDATE ON terminals
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
             WHEN (NEW.state = 'orphaned') EXECUTE FUNCTION refuse_terminal_fence();",
        live_terminal_sql(TERMINAL, HOLDER, None)
    ))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let host = Arc::new(FakeHost::new(&other, TERMINAL, Kill::Proven));
        let killed = terminals(&daemon, &host)
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(!matches!(killed, Ok(true)), "{killed:?}");
        assert_eq!(host.lists(), 1, "the identity was read before the fence");
        assert_eq!(host.kills(), 0, "no kill without a committed fence");
        assert_eq!(
            row(&other, TERMINAL).await,
            ("live".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A bind that reaches the row while expiry holds it (here, while the host answers the
/// identity read) waits on the row lock, then finds the fence and is refused. The row
/// ends exited and still bound to the expiring session.
#[test]
fn a_bind_waiting_on_the_row_finds_the_fence() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000061);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.list_gate = Some(Gate::default());
        let host = Arc::new(host);
        let ports = Arc::new(terminals(&daemon, &host));
        let expiry = tokio::spawn({
            let ports = Arc::clone(&ports);
            async move { ports.terminate_tracked(HOLDER, TERMINAL).await }
        });
        let gate = host.list_gate.as_ref().expect("list gate");
        timeout(DEADLINE, gate.entered.notified())
            .await
            .expect("expiry reads the identity");
        let (pid, waiter) = oneshot::channel();
        let rebind = tokio::spawn({
            let other = Arc::clone(&other);
            async move { bind_reporting(&other, TERMINAL, pid).await }
        });
        lock_waiter(&other, waiter).await;
        assert!(
            !rebind.is_finished(),
            "the bind waits on the row expiry holds"
        );
        gate.release.notify_one();
        let killed = timeout(DEADLINE, expiry).await.expect("expiry ends")?;
        assert!(matches!(killed, Ok(true)), "{killed:?}");
        let outcome = timeout(DEADLINE, rebind).await.expect("the bind ends")?;
        assert_eq!(outcome, BindOutcome::Refused);
        assert_eq!(
            row(&other, TERMINAL).await,
            ("exited".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// No row lock is held across the kill: a bind arriving while the host holds the kill
/// is refused at once by the committed fence.
#[test]
fn a_bind_during_the_kill_is_refused_without_waiting() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000071);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.kill_gate = Some(Gate::default());
        let host = Arc::new(host);
        let ports = Arc::new(terminals(&daemon, &host));
        let expiry = tokio::spawn({
            let ports = Arc::clone(&ports);
            async move { ports.terminate_tracked(HOLDER, TERMINAL).await }
        });
        let gate = host.kill_gate.as_ref().expect("kill gate");
        timeout(DEADLINE, gate.entered.notified())
            .await
            .expect("the kill reaches the host");
        let outcome = timeout(BLOCKED * 3, bind(&other, TERMINAL, RIVAL, Some(HOLDER)))
            .await
            .expect("the bind does not wait on the kill");
        assert_eq!(outcome, BindOutcome::Refused);
        gate.release.notify_one();
        let killed = timeout(DEADLINE, expiry).await.expect("expiry ends")?;
        assert!(matches!(killed, Ok(true)), "{killed:?}");
        assert_eq!(
            row(&other, TERMINAL).await,
            ("exited".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// Python's exit settlement never deadlocks against expiry. While expiry holds the row
/// it waits, then settles the committed fence itself; expiry's own settlement finds
/// nothing left to change and still reports the proven kill.
#[test]
fn python_exit_settlement_waits_on_the_row_without_deadlock() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26354300_0000_4000_8000_000000000081);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.list_gate = Some(Gate::default());
        host.kill_gate = Some(Gate::default());
        let host = Arc::new(host);
        let ports = Arc::new(terminals(&daemon, &host));
        let expiry = tokio::spawn({
            let ports = Arc::clone(&ports);
            async move { ports.terminate_tracked(HOLDER, TERMINAL).await }
        });
        let list_gate = host.list_gate.as_ref().expect("list gate");
        timeout(DEADLINE, list_gate.entered.notified())
            .await
            .expect("expiry reads the identity");
        let (pid, waiter) = oneshot::channel();
        let settle = tokio::spawn({
            let other = Arc::clone(&other);
            async move { python_mark_exited(&other, TERMINAL, pid).await }
        });
        lock_waiter(&other, waiter).await;
        assert!(
            !settle.is_finished(),
            "the settlement waits on the row expiry holds"
        );
        list_gate.release.notify_one();

        let kill_gate = host.kill_gate.as_ref().expect("kill gate");
        timeout(DEADLINE, kill_gate.entered.notified())
            .await
            .expect("the kill reaches the host");
        let settled = timeout(DEADLINE, settle)
            .await
            .expect("the settlement ends")?;
        assert_eq!(
            settled, 1,
            "Python settles the fenced row while the host kills"
        );
        kill_gate.release.notify_one();

        let killed = timeout(DEADLINE, expiry).await.expect("expiry ends")?;
        assert!(matches!(killed, Ok(true)), "{killed:?}");
        assert_eq!(host.kills(), 1);
        assert_eq!(
            row(&other, TERMINAL).await,
            ("exited".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A row another machine records is refused before the host opens: no dial, no list, no
/// fence and no kill, and the row stays live with its holder.
#[test]
fn expiry_refuses_another_machines_row_before_opening_the_host() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26589300_0000_4000_8000_000000000001);
    const ELSEWHERE: Uuid = Uuid::from_u128(0x26589000_0000_4000_8000_000000000009);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.machine = ELSEWHERE;
        let host = Arc::new(host);
        let killed = terminals(&daemon, &host)
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(matches!(killed, Ok(false)), "{killed:?}");
        assert_eq!(
            (host.opens(), host.lists(), host.kills()),
            (0, 0, 0),
            "the host is never opened"
        );
        assert_eq!(
            row(&other, TERMINAL).await,
            ("live".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// The host is dialled before expiry takes the row lock, so neither the host's settings
/// read nor the dial runs while the row is held.
#[test]
fn expiry_opens_the_host_before_taking_the_row_lock() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26589300_0000_4000_8000_000000000002);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.probe_lock = true;
        let host = Arc::new(host);
        let killed = terminals(&daemon, &host)
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(matches!(killed, Ok(true)), "{killed:?}");
        assert_eq!(host.lock_free_at_open(), vec![true], "one open, lock free");
        assert_eq!(host.states_at_kill(), vec!["orphaned"]);
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A row rebound while the host opens, outside the row lock, is refused under the lock.
#[test]
fn expiry_rechecks_the_holder_under_the_row_lock() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26589300_0000_4000_8000_000000000004);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.rebind_at_open = Some(RIVAL);
        let host = Arc::new(host);
        let killed = terminals(&daemon, &host)
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(matches!(killed, Ok(false)), "{killed:?}");
        assert_eq!(
            (host.opens(), host.lists(), host.kills()),
            (1, 0, 0),
            "opened, then refused before any read or kill"
        );
        assert_eq!(
            row(&other, TERMINAL).await,
            ("live".to_owned(), Some(RIVAL))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// A lease whose effects no announcement may use.
pub(super) struct NoEffects;

impl TerminalEffects for NoEffects {
    fn terminal(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        panic!("an announcement reads no terminal")
    }
    fn machine_owner(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        panic!("an announcement reads no machine owner")
    }
    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        panic!("an announcement locates no terminal")
    }
    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        panic!("an announcement opens no terminal")
    }
    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        panic!("an announcement reads no history")
    }
    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        panic!("an announcement creates no terminal")
    }
    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        panic!("an announcement kills no terminal")
    }
}

/// Records each broadcast beside the state a separate connection reads when it is made.
struct Broadcasts {
    reader: Mutex<postgres::Client>,
    seen: Mutex<Vec<(Value, String)>>,
    refuse: bool,
}

impl Broadcasts {
    fn new(reader: postgres::Client, refuse: bool) -> Arc<Self> {
        Arc::new(Self {
            reader: Mutex::new(reader),
            seen: Mutex::new(Vec::new()),
            refuse,
        })
    }

    /// The event, number and committed state of each broadcast about `terminal`, after
    /// checking what every one carries.
    fn events(&self, terminal: Uuid, epoch: &Value) -> Vec<(String, u64, String)> {
        let seen = self.seen.lock().expect("broadcasts");
        seen.iter()
            .filter(|(event, _)| event["terminal_id"] == terminal.to_string())
            .map(|(event, state)| {
                assert_eq!(event["type"], "terminal_event");
                assert_eq!(&event["daemon_epoch"], epoch);
                assert!(event["timestamp"].is_string(), "{event}");
                let name = event["event"].as_str().expect("an event name").to_owned();
                (
                    name,
                    event["seq"].as_u64().expect("a number"),
                    state.clone(),
                )
            })
            .collect()
    }
}

impl FramePublisher for Broadcasts {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        assert_eq!(frames, [filter.to_string()], "the frame is the event");
        let terminal = filter["terminal_id"].as_str().expect("a terminal id");
        // The blocking client needs a thread outside the test's runtime.
        let state: String = std::thread::scope(|scope| {
            let read = scope.spawn(|| {
                self.reader
                    .lock()
                    .expect("reader")
                    .query_one(
                        "SELECT state FROM terminals WHERE id = $1::text::uuid",
                        &[&terminal],
                    )
                    .expect("the terminal row")
                    .get(0)
            });
            read.join().expect("the read ends")
        });
        let mut seen = self.seen.lock().expect("broadcasts");
        seen.push((filter.clone(), state));
        if self.refuse {
            Err(PublishRefused)
        } else {
            Ok(())
        }
    }
}

/// A handle whose lease is bound, and the epoch that lease stamps. Needs a runtime.
fn leased() -> (Arc<TerminalHandle>, Value) {
    let lease = TerminalLease::new(Arc::new(NoEffects));
    let epoch = lease.inventory_snapshot()["daemon_epoch"].clone();
    let handle = Arc::new(TerminalHandle::default());
    handle.bind(lease);
    (handle, epoch)
}

/// The broadcast of `state`, made once a separate connection could read it.
fn announced(state: &str, seq: u64) -> (String, u64, String) {
    (state.to_owned(), seq, state.to_owned())
}

/// Python announces every row it commits `exited` or `orphaned`
/// (`storage/terminal_settlement.py`, `_cas`): here the fence, then a proven settle.
#[test]
fn expiry_announces_each_state_it_commits() -> anyhow::Result<()> {
    const PROVEN: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000011);
    const UNPROVEN: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000012);
    let (database, mut client) = database()?;
    for terminal in [PROVEN, UNPROVEN] {
        client.batch_execute(&live_terminal_sql(terminal, HOLDER, None))?;
    }
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    let broadcasts = Broadcasts::new(client, false);
    runtime()?.block_on(async {
        let (handle, epoch) = leased();
        for (terminal, kill, proven, expected) in [
            (
                PROVEN,
                Kill::Proven,
                true,
                vec![announced("orphaned", 1), announced("exited", 2)],
            ),
            (
                UNPROVEN,
                Kill::NotKilled,
                false,
                vec![announced("orphaned", 3)],
            ),
        ] {
            let host = Arc::new(FakeHost::new(&other, terminal, kill));
            let publisher: Arc<dyn FramePublisher> = broadcasts.clone();
            let killed = terminals(&daemon, &host)
                .announcing(Arc::clone(&handle), publisher)
                .terminate_tracked(HOLDER, terminal)
                .await;
            assert!(
                matches!(killed, Ok(answer) if answer == proven),
                "{kill:?}: {killed:?}"
            );
            assert_eq!(broadcasts.events(terminal, &epoch), expected, "{kill:?}");
        }
    });
    drop((daemon, broadcasts));
    database.teardown()?;
    Ok(())
}

/// Python announces the row it settles while the host kills, so expiry does not.
#[test]
fn expiry_announces_no_settle_it_did_not_commit() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000013);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    let broadcasts = Broadcasts::new(client, false);
    runtime()?.block_on(async {
        let (handle, epoch) = leased();
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.kill_gate = Some(Gate::default());
        let host = Arc::new(host);
        let publisher: Arc<dyn FramePublisher> = broadcasts.clone();
        let ports = terminals(&daemon, &host).announcing(handle, publisher);
        let expiry = tokio::spawn(async move { ports.terminate_tracked(HOLDER, TERMINAL).await });
        let gate = host.kill_gate.as_ref().expect("kill gate");
        timeout(DEADLINE, gate.entered.notified())
            .await
            .expect("the kill reaches the host");
        let (pid, _waiter) = oneshot::channel();
        assert_eq!(python_mark_exited(&other, TERMINAL, pid).await, 1);
        gate.release.notify_one();
        let killed = timeout(DEADLINE, expiry).await.expect("expiry ends")?;
        assert!(matches!(killed, Ok(true)), "{killed:?}");
        assert_eq!(
            broadcasts.events(TERMINAL, &epoch),
            [announced("orphaned", 1)]
        );
        anyhow::Ok(())
    })?;
    drop((daemon, broadcasts));
    database.teardown()?;
    Ok(())
}

/// An announcement is best effort: without a lease nothing is sent, and a refused broadcast
/// changes nothing. A refused expiry commits no state, so it announces none.
#[test]
fn expiry_answers_the_same_whatever_it_announces() -> anyhow::Result<()> {
    const UNLEASED: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000014);
    const FOREIGN: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000015);
    const REFUSED: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000016);
    let (database, mut client) = database()?;
    client.batch_execute(&format!(
        "{}{}{}",
        live_terminal_sql(UNLEASED, HOLDER, None),
        live_terminal_sql(FOREIGN, RIVAL, None),
        live_terminal_sql(REFUSED, HOLDER, None),
    ))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    let broadcasts = Broadcasts::new(client, true);
    runtime()?.block_on(async {
        let (handle, epoch) = leased();
        for (terminal, handle, proven, state, expected) in [
            (UNLEASED, Arc::default(), true, "exited", vec![]),
            (FOREIGN, Arc::clone(&handle), false, "live", vec![]),
            (
                REFUSED,
                handle,
                true,
                "exited",
                vec![announced("orphaned", 1), announced("exited", 2)],
            ),
        ] {
            let host = Arc::new(FakeHost::new(&other, terminal, Kill::Proven));
            let publisher: Arc<dyn FramePublisher> = broadcasts.clone();
            let killed = terminals(&daemon, &host)
                .announcing(handle, publisher)
                .terminate_tracked(HOLDER, terminal)
                .await;
            assert!(
                matches!(killed, Ok(answer) if answer == proven),
                "{terminal}: {killed:?}"
            );
            assert_eq!(row(&other, terminal).await.0, state, "{terminal}");
            assert_eq!(broadcasts.events(terminal, &epoch), expected, "{terminal}");
        }
    });
    drop((daemon, broadcasts));
    database.teardown()?;
    Ok(())
}

/// The production owner over a real tracked row, recording the untracked kill instead of
/// sending it.
struct NoUntrackedKill {
    owner: SessionTerminals,
    untracked: AtomicUsize,
}

impl ExpiryTerminal for NoUntrackedKill {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        self.owner.find_tracked(session_id)
    }

    fn terminate_tracked(
        &self,
        session_id: Uuid,
        terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        self.owner.terminate_tracked(session_id, terminal_id)
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        _context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        self.untracked.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { false })
    }

    fn clear_trackers(&self, session_id: Uuid) {
        self.owner.clear_trackers(session_id);
    }
}

/// A real tracked row whose kill the owner refuses never falls back to the untracked
/// kill, though the session records a process that kill could reach.
#[test]
fn expiry_never_falls_back_to_the_untracked_kill_for_a_tracked_row() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26589300_0000_4000_8000_000000000005);
    const ELSEWHERE: Uuid = Uuid::from_u128(0x26589000_0000_4000_8000_000000000009);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    client.batch_execute(&format!(
        "UPDATE sessions
             SET terminal_context = '{{\"parent_pid\": 4242, \"parent_name\": \"agent-cli\"}}'::jsonb
         WHERE id = '{HOLDER}';"
    ))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    runtime()?.block_on(async {
        let mut host = FakeHost::new(&other, TERMINAL, Kill::Proven);
        host.machine = ELSEWHERE;
        let host = Arc::new(host);
        let terminal = NoUntrackedKill {
            owner: terminals(&daemon, &host),
            untracked: AtomicUsize::new(0),
        };
        let caller = Caller::ApiKey {
            user_id: USER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "synthetic-expiry-caller".into(),
        };
        let sink: StatusSink = Arc::new(|_: StatusEffects| {});
        let answer = expire_session(Some(&daemon), &caller, HOLDER, &terminal, sink)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(
            answer,
            json!({"status": "expired", "session_id": HOLDER, "terminal_killed": false})
        );
        assert_eq!(
            terminal.untracked.load(Ordering::SeqCst),
            0,
            "no untracked kill"
        );
        assert_eq!((host.opens(), host.kills()), (0, 0));
        assert_eq!(
            row(&other, TERMINAL).await,
            ("live".to_owned(), Some(HOLDER))
        );
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}

/// The production owner binds a host only for a home whose machine id is a UUID. Bound, a
/// home with no gterm host listening refuses the kill and leaves the row live; unbound,
/// tracked termination is unavailable. Each home is a fresh temporary directory, so the
/// default socket directory resolves under it and nothing can reach a running host.
#[test]
fn the_production_owner_binds_a_host_from_the_home() -> anyhow::Result<()> {
    const TERMINAL: Uuid = Uuid::from_u128(0x26589300_0000_4000_8000_000000000003);
    let (database, mut client) = database()?;
    client.batch_execute(&live_terminal_sql(TERMINAL, HOLDER, None))?;
    let daemon = pool(&database, "gobby-gdaemon-expiry", 2)?;
    let other = pool(&database, "gobby-gdaemon-expiry-other", 4)?;
    let bound = tempfile::tempdir()?;
    std::fs::write(bound.path().join("machine_id"), format!("{MACHINE}\n"))?;
    let missing = tempfile::tempdir()?;
    let malformed = tempfile::tempdir()?;
    std::fs::write(malformed.path().join("machine_id"), "not-a-uuid")?;
    runtime()?.block_on(async {
        let killed = SessionTerminals::for_home(Arc::clone(&daemon), bound.path())
            .terminate_tracked(HOLDER, TERMINAL)
            .await;
        assert!(matches!(killed, Ok(false)), "{killed:?}");
        assert_eq!(
            row(&other, TERMINAL).await,
            ("live".to_owned(), Some(HOLDER))
        );
        for home in [missing.path(), malformed.path()] {
            let refused = SessionTerminals::for_home(Arc::clone(&daemon), home)
                .terminate_tracked(HOLDER, TERMINAL)
                .await;
            assert!(
                matches!(&refused, Err(error) if error.class() == DomainErrorClass::Unavailable),
                "{refused:?}"
            );
        }
        anyhow::Ok(())
    })?;
    drop((daemon, client));
    database.teardown()?;
    Ok(())
}
