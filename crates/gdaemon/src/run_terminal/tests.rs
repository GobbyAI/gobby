//! RED 5113, the adapter rows 1-12 and 16-18: one run's terminal through a scripted gterm
//! host behind a real `ControlClient`, over terminal rows on the isolated test hub.
//!
//! Rows without real processes use a fake process table. Rows 6, 16 and 18 use real groups,
//! only children these tests spawn into a new group of their own; a guard SIGKILLs that
//! group and reaps its leader on every exit path, and every wait is bounded. Rows 6.1 and
//! 6.2 reap the leader as soon as it exits, as the gterm host reaps its own children. A hub row
//! fails, never skips, when `DATABASE_URL` is unset.

use std::collections::VecDeque;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::group::{GroupSystem, Signal, System};
use gobby_core::process_identity::table;
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::control::{ControlClient, ControlError};
use gobby_terminals::repository;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{RunHost, RunHostControl, RunTerminals};

mod gterm_host;

const PROJECT: Uuid = Uuid::from_u128(0x51130000_0000_4000_8000_000000000001);
const USER: Uuid = Uuid::from_u128(0x51130000_0000_4000_8000_000000000002);
const MACHINE: Uuid = Uuid::from_u128(0x51130000_0000_4000_8000_000000000003);
const SESSION: Uuid = Uuid::from_u128(0x51130000_0000_4000_8000_000000000004);
const RUN: Uuid = Uuid::from_u128(0x51130000_0000_4000_8000_000000000005);
const TERMINAL: Uuid = Uuid::from_u128(0x51130000_0000_4000_8000_000000000006);
const EPOCH: &str = "epoch-run-terminal";
const SLOT: &str = "ht-5113";
const PGID: i64 = 4242;
/// The row keeps Python's integer seconds; the host and the table report an f64.
const BORN: i64 = 1_700_000_000;
const TABLE_BORN: f64 = 1_700_000_000.73;
const DEADLINE: Duration = Duration::from_secs(2);
const SHORT: Duration = Duration::from_millis(300);
/// What a bounded call may take past its deadline: the answer's trip and the release.
const MARGIN: Duration = Duration::from_secs(1);
const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

// ---- hub -------------------------------------------------------------------------------

struct Hub {
    _database: RunDatabase,
    pool: Arc<Pool>,
}

async fn hub() -> Result<Hub> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-run-terminal-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{USER}', 'run-terminal@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{MACHINE}', 'run-terminal', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'run-terminal');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                 session_type, status)
             VALUES ('{SESSION}', 'external-run', '{MACHINE}', 'claude', '{PROJECT}', 1,
                     'terminal', 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
                 VALUES ('{RUN}', '{MACHINE}', '{SESSION}', 'claude', 'fixture', 'running');"
        ))
        .await?;
    Ok(Hub {
        _database: database,
        pool,
    })
}

/// The run's live native row, as Python records a committed spawn
/// (`spawn_executor_runtime.py:380-391`), with `process` as given.
async fn live_row(pool: &Pool, process: Value) -> Result<TerminalIncarnation> {
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch, process)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'spawn-{TERMINAL}', '{MACHINE}',
                 '{PROJECT}', '{SESSION}', '{RUN}', '{{\"host_terminal_id\": \"{SLOT}\"}}'::jsonb,
                 'native:{EPOCH}:{SLOT}', '{EPOCH}', '{process}'::jsonb);"
        ))
        .await?;
    incarnation(pool).await
}

async fn incarnation(pool: &Pool) -> Result<TerminalIncarnation> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT attempt_generation, host_epoch FROM terminals WHERE id = $1::text::uuid",
            &[&TERMINAL.to_string()],
        )
        .await?;
    Ok(TerminalIncarnation {
        terminal_id: TERMINAL,
        attempt_generation: row.get(0),
        host_epoch: row.get(1),
    })
}

async fn set_process(pool: &Pool, process: Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE terminals SET process = $2::text::jsonb WHERE id = $1::text::uuid",
            &[&TERMINAL.to_string(), &process.to_string()],
        )
        .await?;
    Ok(())
}

fn recorded(pgid: i64, start_time: Value) -> Value {
    json!({"host_terminal_id": SLOT, "pgid": pgid, "start_time": start_time})
}

fn fixture_process() -> Value {
    recorded(PGID, json!(BORN))
}

// ---- scripted host ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kill {
    /// `killed: true`, the slot leaves the inventory and the linked group dies.
    Proven,
    /// `killed: true`, the slot leaves, and the group lives on.
    AckOnly,
    /// An accepted stop is still draining on the host.
    KeepListed,
}

struct FakeHost {
    epoch: String,
    slots: Mutex<Vec<Value>>,
    kill: Kill,
    /// The control connection does not open.
    silent: bool,
    /// `list` never replies.
    hangs: bool,
    /// Scripted `snapshot` replies, in order; the last repeats.
    snapshots: Mutex<VecDeque<Value>>,
    snapshot_requests: Mutex<Vec<Value>>,
    group: Option<Arc<FakeGroups>>,
    /// The pid the host's supervisor proved.
    pid: Option<u32>,
    opens: AtomicUsize,
    kill_requests: Mutex<Vec<Value>>,
    kill_seen: Notify,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            epoch: EPOCH.to_owned(),
            slots: Mutex::new(vec![entry()]),
            kill: Kill::Proven,
            silent: false,
            hangs: false,
            snapshots: Mutex::new(VecDeque::from([snapshot_text("hello")])),
            snapshot_requests: Mutex::new(Vec::new()),
            group: None,
            pid: Some(HOST_PID),
            opens: AtomicUsize::new(0),
            kill_requests: Mutex::new(Vec::new()),
            kill_seen: Notify::new(),
        }
    }

    fn silent() -> Self {
        Self {
            silent: true,
            ..Self::new()
        }
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn kills(&self) -> usize {
        self.kill_requests.lock().expect("kill requests").len()
    }

    fn snapshots_asked(&self) -> Vec<Value> {
        self.snapshot_requests.lock().expect("requests").clone()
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
                    if self.hangs {
                        std::future::pending::<()>().await;
                    }
                    let terminals = self.slots.lock().expect("slots").clone();
                    json!({"ok": true, "epoch": self.epoch, "seq": 1, "terminals": terminals})
                }
                Some("snapshot") => {
                    self.snapshot_requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    let mut scripted = self.snapshots.lock().expect("snapshots");
                    if scripted.len() > 1 {
                        scripted.pop_front().expect("a scripted snapshot")
                    } else {
                        scripted.front().cloned().expect("a scripted snapshot")
                    }
                }
                Some("kill") => {
                    self.kill_requests
                        .lock()
                        .expect("kill requests")
                        .push(request.clone());
                    if self.kill != Kill::KeepListed {
                        self.slots.lock().expect("slots").clear();
                    }
                    if self.kill == Kill::Proven
                        && let Some(group) = &self.group
                    {
                        group.alive.store(false, Ordering::SeqCst);
                    }
                    self.kill_seen.notify_one();
                    json!({"ok": true, "killed": true})
                }
                other => panic!("the run host serves no {other:?}"),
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

/// The host's entry for the committed slot the fixture row records.
fn entry() -> Value {
    json!({
        "host_terminal_id": SLOT,
        "terminal_id": TERMINAL,
        "spawn_key": format!("spawn-{TERMINAL}"),
        "pgid": PGID,
        "start_time": TABLE_BORN,
        "commit_state": "committed",
    })
}

fn snapshot_text(text: &str) -> Value {
    json!({
        "ok": true,
        "mode": "text",
        "text": text,
        "truncated": false,
        "dropped_bytes": 0,
        "total_bytes": text.len(),
    })
}

fn host_refusal(error: &str) -> Value {
    json!({"ok": false, "error": error})
}

struct HostHandle(Arc<FakeHost>);

impl RunHost for HostHandle {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async move {
            self.0.opens.fetch_add(1, Ordering::SeqCst);
            if self.0.silent {
                return Err(ControlError::Io(io::Error::other("host down")));
            }
            let (client_side, host_side) = tokio::io::duplex(64 * 1024);
            tokio::spawn(Arc::clone(&self.0).serve(host_side));
            let mut client = ControlClient::new(client_side);
            client.hello("token").await?;
            Ok(Box::new(client) as Box<dyn RunHostControl>)
        })
    }

    fn pid(&self) -> Option<u32> {
        self.0.pid
    }
}

// ---- fake process table ----------------------------------------------------------------

/// One recorded group. It dies on the host's proven kill, or `dies_after` past a SIGTERM
/// when `dies_on_term`, or on SIGKILL.
struct FakeGroups {
    born: Option<f64>,
    alive: AtomicBool,
    dies_on_term: bool,
    dies_after: Duration,
    term_at: Mutex<Option<Instant>>,
    term_seen: Notify,
    sent: Mutex<Vec<(u32, Signal)>>,
}

impl FakeGroups {
    fn alive(born: Option<f64>) -> Self {
        Self {
            born,
            alive: AtomicBool::new(true),
            dies_on_term: true,
            dies_after: Duration::ZERO,
            term_at: Mutex::new(None),
            term_seen: Notify::new(),
            sent: Mutex::new(Vec::new()),
        }
    }

    fn dead() -> Self {
        let groups = Self::alive(None);
        groups.alive.store(false, Ordering::SeqCst);
        groups
    }

    fn lives_through_term(born: Option<f64>) -> Self {
        Self {
            dies_on_term: false,
            ..Self::alive(born)
        }
    }

    /// Every SIGTERM or SIGKILL asked for; probes are left out.
    fn signals(&self) -> Vec<(u32, Signal)> {
        self.sent
            .lock()
            .expect("sent")
            .iter()
            .copied()
            .filter(|(_, signal)| *signal != Signal::Probe)
            .collect()
    }

    fn is_alive(&self) -> bool {
        if self.dies_on_term
            && let Some(at) = *self.term_at.lock().expect("term")
            && at.elapsed() >= self.dies_after
        {
            self.alive.store(false, Ordering::SeqCst);
        }
        self.alive.load(Ordering::SeqCst)
    }
}

impl GroupSystem for FakeGroups {
    fn start_time(&self, _pid: u32) -> Option<f64> {
        if self.is_alive() { self.born } else { None }
    }

    fn killpg(&self, pgid: u32, signal: Signal) -> io::Result<()> {
        self.sent.lock().expect("sent").push((pgid, signal));
        if !self.is_alive() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        match signal {
            Signal::Probe => {}
            Signal::Term => {
                self.term_at
                    .lock()
                    .expect("term")
                    .get_or_insert_with(Instant::now);
                self.term_seen.notify_one();
            }
            Signal::Kill => self.alive.store(false, Ordering::SeqCst),
        }
        Ok(())
    }

    fn own_lineage(&self) -> Vec<u32> {
        Vec::new()
    }
}

struct GroupsHandle(Arc<FakeGroups>);

impl GroupSystem for GroupsHandle {
    fn start_time(&self, pid: u32) -> Option<f64> {
        self.0.start_time(pid)
    }

    fn killpg(&self, pgid: u32, signal: Signal) -> io::Result<()> {
        self.0.killpg(pgid, signal)
    }

    fn own_lineage(&self) -> Vec<u32> {
        self.0.own_lineage()
    }
}

fn port(
    pool: &Arc<Pool>,
    host: &Arc<FakeHost>,
    groups: Arc<dyn GroupSystem>,
) -> super::RunTerminalPort {
    RunTerminals::new(
        Arc::clone(pool),
        Arc::new(HostHandle(Arc::clone(host))),
        groups,
    )
    .terminal(RUN, TERMINAL)
}

fn faked(groups: &Arc<FakeGroups>) -> Arc<dyn GroupSystem> {
    Arc::new(GroupsHandle(Arc::clone(groups)))
}

fn failure(code: &str) -> EffectFailure {
    EffectFailure {
        code: code.to_owned(),
        stage: None,
    }
}

const PGID_U32: u32 = 4242;
/// The scripted host's pid: above every platform's pid limit, so no group here has it.
const HOST_PID: u32 = 99_999_999;

// ---- real groups -----------------------------------------------------------------------

/// A group this test spawned: its pgid is its leader's pid.
struct OwnGroup {
    leader: Child,
    reaped: bool,
    /// A member outlives the leader and holds the pgid after the reap.
    member: bool,
}

impl OwnGroup {
    fn spawn(script: &str) -> Self {
        let leader = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .process_group(0)
            .spawn()
            .expect("spawn a test group");
        Self {
            leader,
            reaped: false,
            member: false,
        }
    }

    fn with_member(mut self) -> Self {
        self.member = true;
        self
    }

    fn pgid(&self) -> i64 {
        i64::from(self.leader.id())
    }

    /// The row's record of this group: the leader's pgid and exact start time.
    fn record(&self) -> Value {
        let born = wait_for(|| table::start_time(self.leader.id())).expect("leader born");
        recorded(self.pgid(), json!(born))
    }

    /// Reaps the leader if it has exited, without waiting.
    fn reaped_now(&mut self) -> bool {
        if matches!(self.leader.try_wait(), Ok(Some(_))) {
            self.reaped = true;
        }
        self.reaped
    }

    fn reap_leader(&mut self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self
                .leader
                .try_wait()
                .expect("wait for the leader")
                .is_some()
            {
                self.reaped = true;
                return;
            }
            std::thread::sleep(POLL);
        }
        panic!("the leader did not exit within {WAIT:?}");
    }
}

impl Drop for OwnGroup {
    fn drop(&mut self) {
        // A reaped group with no member left has freed its pgid: signal nothing.
        if (!self.reaped || self.member)
            && let Ok(pgid) = libc::pid_t::try_from(self.leader.id())
        {
            // SAFETY: killpg takes plain integers; the group is one this test created.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        if !self.reaped {
            let _ = self.leader.kill();
            let _ = self.leader.wait();
        }
    }
}

/// A group whose leader this test reaps as soon as it exits, as the gterm host reaps the
/// leaders it spawned. A zombie-only group still answers `killpg(pgid, 0)` (state Z), so a
/// stopped group empties only once its parent reaps the leader.
///
/// A reaper thread owns the group and polls `try_wait` until the leader exits or the test
/// ends. Drop stops and joins it; a group still unreaped then gets [`OwnGroup`]'s drop, and a
/// reaped one with no member gets no signal.
struct HostedGroup {
    pgid: i64,
    record: Value,
    done: Arc<AtomicBool>,
    reaper: Option<std::thread::JoinHandle<()>>,
}

impl HostedGroup {
    fn spawn(script: &str) -> Self {
        let mut group = OwnGroup::spawn(script);
        let record = group.record();
        let pgid = group.pgid();
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let reaper = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) && !group.reaped_now() {
                std::thread::sleep(POLL);
            }
        });
        Self {
            pgid,
            record,
            done,
            reaper: Some(reaper),
        }
    }
}

impl Drop for HostedGroup {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(reaper) = self.reaper.take() {
            let _ = reaper.join();
        }
    }
}

fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Some(found) = probe() {
            return Some(found);
        }
        std::thread::sleep(POLL);
    }
    None
}

/// Whether any process is in `pgid`, asked of the kernel directly.
fn member_alive(pgid: i64) -> bool {
    let pgid = libc::pid_t::try_from(pgid).expect("a pid_t pgid");
    // SAFETY: signal 0 delivers nothing.
    let found = unsafe { libc::killpg(pgid, 0) } == 0;
    found || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// A shell that ignores SIGTERM, as do the children it starts.
const IGNORES_TERM: &str = "trap '' TERM; while :; do sleep 0.1; done";

// ---- rows ------------------------------------------------------------------------------

/// Row 1: the host answers and lists the slot. Present; the snapshot is Python's full
/// capture (`native_runtime.py:482-483`, `host_client.py:693`); the kill, then the group
/// proven dead, is `Confirmed`, with no signal of the adapter's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_slot_is_present_captured_and_stopped_once_its_group_is_dead() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost {
        group: Some(Arc::clone(&groups)),
        ..FakeHost::new()
    });
    let terminal = port(&hub.pool, &host, faked(&groups));

    assert_eq!(
        terminal.present(Some(&bound)).await,
        Ok(Held::Attempt(true))
    );
    assert_eq!(
        terminal.capture(Some(&bound)).await,
        Ok(Held::Attempt(Some(CapturedOutput {
            text: "hello".into(),
            truncated: false,
            dropped_bytes: Some(0),
            total_bytes: Some(5),
        })))
    );
    let asked = host.snapshots_asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["host_terminal_id"], SLOT);
    assert_eq!(asked[0]["mode"], "text");
    assert_eq!(asked[0]["max_lines"], 10_000);
    assert_eq!(asked[0]["max_bytes"], 262_144);
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert_eq!(host.kills(), 1);
    assert_eq!(groups.signals(), Vec::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_capture_checks_binding_before_requesting_bounded_tail() -> Result<()> {
    let hub = hub().await?;
    live_row(&hub.pool, fixture_process()).await?;
    let host = Arc::new(FakeHost::new());
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let terminal = port(&hub.pool, &host, faked(&groups));
    let mut bound = hub
        .pool
        .transaction(None, async |tx| repository::get(tx, TERMINAL).await)
        .await?
        .expect("seeded terminal");

    assert!(matches!(
        terminal.capture_tail(&bound, 200).await,
        Ok(Held::Attempt(Some(output))) if output.text == "hello"
    ));
    bound.locator = Some(json!({"host_terminal_id": "stale-slot"}));
    assert_eq!(
        terminal.capture_tail(&bound, 200).await,
        Ok(Held::OtherAttempt)
    );
    let asked = host.snapshots_asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["max_lines"], 200);
    assert_eq!(asked[0]["max_bytes"], 262_144);
    Ok(())
}

/// Row 2: a kill acknowledgement with the group still alive at the deadline is
/// `Uncertain`, never `Confirmed`, and the call stays bounded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_ack_with_the_group_still_alive_is_uncertain() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::lives_through_term(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost {
        kill: Kill::AckOnly,
        group: Some(Arc::clone(&groups)),
        ..FakeHost::new()
    });
    let terminal = port(&hub.pool, &host, faked(&groups));

    let started = Instant::now();
    assert_eq!(
        terminal.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    assert!(
        started.elapsed() < SHORT + MARGIN,
        "bounded by the deadline"
    );
    assert_eq!(host.kills(), 1);
    Ok(())
}

/// Row 3: a listing without the slot, with the recorded group alive: present, and the
/// stop takes the group path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_without_the_slot_and_a_live_group_is_present_and_stopped_by_the_group()
-> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost::new());
    host.slots.lock().expect("slots").clear();
    let terminal = port(&hub.pool, &host, faked(&groups));

    assert_eq!(
        terminal.present(Some(&bound)).await,
        Ok(Held::Attempt(true))
    );
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert_eq!(host.kills(), 0);
    assert_eq!(groups.signals(), vec![(PGID_U32, Signal::Term)]);
    Ok(())
}

/// Row 4: a bound attempt the row no longer holds is `OtherAttempt` for all three, with no
/// host call and no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_attempt_is_left_alone() -> Result<()> {
    let hub = hub().await?;
    let mut bound = live_row(&hub.pool, fixture_process()).await?;
    bound.attempt_generation += 1;
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost::new());
    let terminal = port(&hub.pool, &host, faked(&groups));

    assert_eq!(terminal.present(Some(&bound)).await, Ok(Held::OtherAttempt));
    assert_eq!(terminal.capture(Some(&bound)).await, Ok(Held::OtherAttempt));
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::OtherAttempt)
    );
    assert_eq!(host.opens(), 0);
    assert_eq!(groups.signals(), Vec::new());
    Ok(())
}

/// A row that is not of the run the port was made for is `OtherAttempt` for all three, whether
/// or not the caller names an attempt, with no host call and no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_of_another_owner_is_left_alone() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    hub.pool
        .get()
        .await?
        .batch_execute(&format!(
            "UPDATE terminals SET agent_run_id = NULL WHERE id = '{TERMINAL}'"
        ))
        .await?;
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost::new());
    let terminal = port(&hub.pool, &host, faked(&groups));

    for bound in [Some(&bound), None] {
        assert_eq!(terminal.present(bound).await, Ok(Held::OtherAttempt));
        assert_eq!(terminal.capture(bound).await, Ok(Held::OtherAttempt));
        assert_eq!(terminal.stop(bound, DEADLINE).await, Ok(Held::OtherAttempt));
    }
    assert_eq!(host.opens(), 0);
    assert_eq!(groups.signals(), Vec::new());
    Ok(())
}

/// Row 5: a silent host and a recorded group proven dead: absent, and the stop is
/// `Confirmed` with no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_host_and_a_dead_group_is_absent_and_stopped_without_a_signal() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::dead());
    let host = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &host, faked(&groups));

    assert_eq!(
        terminal.present(Some(&bound)).await,
        Ok(Held::Attempt(false))
    );
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert_eq!(groups.signals(), Vec::new());
    Ok(())
}

/// Row 6: a silent host and a real group whose leader matches. SIGTERM that ends it is
/// `Confirmed` once the leader's parent reaps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_host_stops_a_proven_group_with_sigterm() -> Result<()> {
    let hub = hub().await?;
    let group = HostedGroup::spawn("exec sleep 30");
    let bound = live_row(&hub.pool, group.record.clone()).await?;
    let host = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &host, Arc::new(System));

    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert!(!member_alive(group.pgid));
    Ok(())
}

/// Row 6: a group that lives through SIGTERM is `Uncertain`; the next call, with the same
/// identity, sends SIGKILL and is `Confirmed` once the leader's parent reaps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_that_lives_through_sigterm_is_killed_on_the_next_call() -> Result<()> {
    let hub = hub().await?;
    let group = HostedGroup::spawn(IGNORES_TERM);
    let bound = live_row(&hub.pool, group.record.clone()).await?;
    let host = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &host, Arc::new(System));

    assert_eq!(
        terminal.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    assert!(
        member_alive(group.pgid),
        "SIGTERM is ignored, no SIGKILL yet"
    );
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert!(!member_alive(group.pgid));
    Ok(())
}

/// Row 6: a new identity drops the record of SIGTERM, so the next call sends SIGTERM again,
/// never SIGKILL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_identity_gets_sigterm_again() -> Result<()> {
    let hub = hub().await?;
    let first = OwnGroup::spawn(IGNORES_TERM);
    let bound = live_row(&hub.pool, first.record()).await?;
    let host = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &host, Arc::new(System));

    assert_eq!(
        terminal.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    let second = OwnGroup::spawn(IGNORES_TERM);
    set_process(&hub.pool, second.record()).await?;
    assert_eq!(
        terminal.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    assert!(
        member_alive(second.pgid()),
        "the new group got SIGTERM only"
    );
    Ok(())
}

/// Row 7: a silent host and no usable identity: no pgid, a pgid of 1, a leader whose start
/// time differs, the host's own group, or any group while the host's pid is unknown. Neither
/// present nor stop is proven, and nothing is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_usable_identity_proves_nothing_and_sends_nothing() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let host = Arc::new(FakeHost::silent());
    let cases = [
        (
            "no pgid",
            json!({"host_terminal_id": SLOT, "start_time": BORN}),
            Some(TABLE_BORN),
        ),
        ("pgid 1", recorded(1, json!(BORN)), Some(TABLE_BORN)),
        ("other leader", fixture_process(), Some(TABLE_BORN + 60.0)),
    ];
    for (case, process, born) in cases {
        set_process(&hub.pool, process).await?;
        let groups = Arc::new(FakeGroups::alive(born));
        let terminal = port(&hub.pool, &host, faked(&groups));
        assert_eq!(
            terminal.present(Some(&bound)).await,
            Err(failure("presence_unproven")),
            "{case}"
        );
        assert_eq!(
            terminal.stop(Some(&bound), DEADLINE).await,
            Err(failure("stop_unproven")),
            "{case}"
        );
        assert_eq!(groups.signals(), Vec::new(), "{case}");
    }

    // The host's own group: a recorded pgid equal to the host's pid, whose leader reads the
    // recorded birth, is refused; nothing reaches killpg, not even a probe.
    set_process(&hub.pool, fixture_process()).await?;
    let host = Arc::new(FakeHost {
        pid: Some(PGID_U32),
        ..FakeHost::silent()
    });
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let terminal = port(&hub.pool, &host, faked(&groups));
    let present = terminal.present(Some(&bound)).await;
    let stopped = terminal.stop(Some(&bound), DEADLINE).await;
    let sent = groups.sent.lock().expect("sent").clone();
    assert_eq!(
        (present, stopped, sent),
        (
            Err(failure("presence_unproven")),
            Err(failure("stop_unproven")),
            Vec::new()
        ),
        "the host's group"
    );

    // No host pid is known: the host's group cannot be told apart, so nothing is proven or
    // sent, even for a group whose leader reads the recorded birth.
    let host = Arc::new(FakeHost {
        pid: None,
        ..FakeHost::silent()
    });
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let terminal = port(&hub.pool, &host, faked(&groups));
    let present = terminal.present(Some(&bound)).await;
    let stopped = terminal.stop(Some(&bound), DEADLINE).await;
    let sent = groups.sent.lock().expect("sent").clone();
    assert_eq!(
        (present, stopped, sent),
        (
            Err(failure("presence_unproven")),
            Err(failure("stop_unproven")),
            Vec::new()
        ),
        "no host pid"
    );
    Ok(())
}

/// Row 8: a host at another epoch is silent: its listing and its kill are never trusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_at_another_epoch_is_treated_as_silent() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let host = Arc::new(FakeHost {
        epoch: "epoch-after-restart".into(),
        ..FakeHost::new()
    });

    let dead = Arc::new(FakeGroups::dead());
    let terminal = port(&hub.pool, &host, faked(&dead));
    assert_eq!(
        terminal.present(Some(&bound)).await,
        Ok(Held::Attempt(false))
    );
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );

    let live = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let terminal = port(&hub.pool, &host, faked(&live));
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert_eq!(live.signals(), vec![(PGID_U32, Signal::Term)]);
    assert_eq!(host.kills(), 0, "no kill goes to a stale host");
    Ok(())
}

/// Row 9: two concurrent stops for one attempt dispatch once and both get its outcome; a
/// call after it settled dispatches nothing more to a dead group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_stops_for_one_attempt_dispatch_once() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups {
        dies_after: SHORT,
        ..FakeGroups::alive(Some(TABLE_BORN))
    });
    let host = Arc::new(FakeHost::silent());
    let terminals = RunTerminals::new(
        Arc::clone(&hub.pool),
        Arc::new(HostHandle(Arc::clone(&host))),
        faked(&groups),
    );
    let first = terminals.terminal(RUN, TERMINAL);
    let second = terminals.terminal(RUN, TERMINAL);

    let (one, two) = tokio::join!(
        first.stop(Some(&bound), DEADLINE),
        second.stop(Some(&bound), DEADLINE)
    );
    assert_eq!(one, Ok(Held::Attempt(StopOutcome::Confirmed)));
    assert_eq!(two, Ok(Held::Attempt(StopOutcome::Confirmed)));
    assert_eq!(groups.signals(), vec![(PGID_U32, Signal::Term)]);

    assert_eq!(
        first.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert_eq!(groups.signals(), vec![(PGID_U32, Signal::Term)]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_stop_repeated_after_daemon_restart_stays_bound_to_its_slot() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::lives_through_term(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost {
        kill: Kill::KeepListed,
        ..FakeHost::new()
    });
    let old = port(&hub.pool, &host, faked(&groups));
    let mut first = Box::pin(old.stop(Some(&bound), DEADLINE));
    tokio::select! {
        outcome = &mut first => panic!("stop settled before the host drained: {outcome:?}"),
        () = host.kill_seen.notified() => {}
    }
    let new = port(&hub.pool, &host, faked(&groups));
    drop(first);
    drop(old);

    assert_eq!(
        new.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    groups.alive.store(false, Ordering::SeqCst);
    assert_eq!(
        new.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain)),
        "a dead group does not settle a still-listed slot"
    );
    host.slots.lock().expect("slots").clear();
    assert_eq!(
        new.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    {
        let requests = host.kill_requests.lock().expect("kill requests");
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            assert_eq!(request["host_terminal_id"], SLOT);
        }
    }

    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1
             WHERE id = $1::text::uuid",
            &[&TERMINAL.to_string()],
        )
        .await?;
    assert_eq!(
        incarnation(&hub.pool).await?.attempt_generation,
        bound.attempt_generation + 1
    );
    let opens = host.opens();
    assert_eq!(
        new.stop(Some(&bound), DEADLINE).await,
        Ok(Held::OtherAttempt)
    );
    assert_eq!(host.opens(), opens);
    assert_eq!(host.kills(), 3);
    assert!(groups.signals().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_stop_repeated_after_daemon_restart_rechecks_the_leader() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::lives_through_term(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost::silent());
    let old = port(&hub.pool, &host, faked(&groups));
    let mut first = Box::pin(old.stop(Some(&bound), DEADLINE));
    tokio::select! {
        outcome = &mut first => panic!("stop settled before the group exited: {outcome:?}"),
        () = groups.term_seen.notified() => {}
    }
    let new = port(&hub.pool, &host, faked(&groups));
    drop(first);
    drop(old);

    assert_eq!(groups.signals(), vec![(PGID_U32, Signal::Term)]);
    assert_eq!(
        new.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    assert_eq!(groups.signals(), vec![(PGID_U32, Signal::Term); 2]);

    let reused_group = Arc::new(FakeGroups::alive(Some(TABLE_BORN + 10.0)));
    let new = port(&hub.pool, &host, faked(&reused_group));
    assert!(new.stop(Some(&bound), DEADLINE).await.is_err());
    assert!(reused_group.signals().is_empty());
    assert!(reused_group.is_alive());

    reused_group.alive.store(false, Ordering::SeqCst);
    assert_eq!(
        new.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed))
    );
    assert!(reused_group.signals().is_empty());
    Ok(())
}

/// Row 10: a silent host has no capture; `not_found` is no output; `capture_busy` is
/// retried up to Python's five attempts (`native_runtime.py:71-73`) and no further.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_needs_the_host_and_retries_transient_refusals_five_times() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));

    let silent = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &silent, faked(&groups));
    assert_eq!(
        terminal.capture(Some(&bound)).await,
        Err(failure("capture_unavailable"))
    );

    let gone = Arc::new(FakeHost::new());
    *gone.snapshots.lock().expect("snapshots") = VecDeque::from([host_refusal("not_found")]);
    let terminal = port(&hub.pool, &gone, faked(&groups));
    assert_eq!(
        terminal.capture(Some(&bound)).await,
        Ok(Held::Attempt(None))
    );

    let busy = Arc::new(FakeHost::new());
    *busy.snapshots.lock().expect("snapshots") = VecDeque::from([
        host_refusal("capture_busy"),
        host_refusal("capture_invalidated"),
        host_refusal("capture_busy"),
        host_refusal("capture_busy"),
        snapshot_text("settled"),
    ]);
    let terminal = port(&hub.pool, &busy, faked(&groups));
    let captured = terminal.capture(Some(&bound)).await;
    assert!(
        matches!(&captured, Ok(Held::Attempt(Some(output))) if output.text == "settled"),
        "{captured:?}"
    );
    assert_eq!(busy.snapshots_asked().len(), 5);

    let stuck = Arc::new(FakeHost::new());
    *stuck.snapshots.lock().expect("snapshots") = VecDeque::from([host_refusal("capture_busy")]);
    let terminal = port(&hub.pool, &stuck, faked(&groups));
    assert_eq!(
        terminal.capture(Some(&bound)).await,
        Err(failure("capture_unavailable"))
    );
    assert_eq!(stuck.snapshots_asked().len(), 5);
    Ok(())
}

/// Row 11: a malformed or duplicate inventory entry is not proof: present is unproven and
/// the stop sends no kill and no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_or_duplicate_entries_prove_nothing() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let mut duplicate = entry();
    duplicate["terminal_id"] = json!(Uuid::from_u128(0x5113_dead));
    let inventories = [
        (
            "malformed",
            vec![entry(), json!({"terminal_id": "x", "pgid": PGID})],
        ),
        ("duplicate", vec![entry(), duplicate]),
    ];
    for (case, slots) in inventories {
        let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
        let host = Arc::new(FakeHost::new());
        *host.slots.lock().expect("slots") = slots;
        let terminal = port(&hub.pool, &host, faked(&groups));
        assert_eq!(
            terminal.present(Some(&bound)).await,
            Err(failure("presence_unproven")),
            "{case}"
        );
        assert!(
            terminal.stop(Some(&bound), DEADLINE).await.is_err(),
            "{case}"
        );
        assert_eq!(host.kills(), 0, "{case}");
        assert_eq!(groups.signals(), Vec::new(), "{case}");
    }
    Ok(())
}

/// Row 12: a host that never answers is bounded by the caller's deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_never_answers_is_bounded_by_the_callers_deadline() -> Result<()> {
    let hub = hub().await?;
    let bound = live_row(&hub.pool, fixture_process()).await?;
    let groups = Arc::new(FakeGroups::dead());
    let host = Arc::new(FakeHost {
        hangs: true,
        ..FakeHost::new()
    });
    let terminal = port(&hub.pool, &host, faked(&groups));

    let started = Instant::now();
    let stopped = tokio::time::timeout(WAIT, terminal.stop(Some(&bound), SHORT)).await;
    assert!(stopped.is_ok(), "the stop returned");
    assert!(
        started.elapsed() < SHORT + MARGIN,
        "bounded by the deadline"
    );
    Ok(())
}

/// Row 16: a real group whose leader exited with a member left (named difference P1).
/// Present; the stop sends nothing and answers `stop_unproven_group` with the code alone;
/// the member lives on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_whose_leader_exited_is_present_and_not_signalled() -> Result<()> {
    let hub = hub().await?;
    let mut group = OwnGroup::spawn("sleep 30 & sleep 0.5; exit 0").with_member();
    let bound = live_row(&hub.pool, group.record()).await?;
    group.reap_leader();
    assert!(
        member_alive(group.pgid()),
        "fixture: the member outlives its leader"
    );
    let host = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &host, Arc::new(System));

    assert_eq!(
        terminal.present(Some(&bound)).await,
        Ok(Held::Attempt(true))
    );
    assert_eq!(
        terminal.stop(Some(&bound), SHORT).await,
        Err(failure("stop_unproven_group"))
    );
    assert!(member_alive(group.pgid()), "no signal reached the member");
    Ok(())
}

/// Row 17: no row means no group to check: present unproven, no capture, and the stop sends
/// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_row_proves_nothing() -> Result<()> {
    let hub = hub().await?;
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let host = Arc::new(FakeHost::new());
    let terminal = port(&hub.pool, &host, faked(&groups));

    assert_eq!(
        terminal.present(None).await,
        Err(failure("presence_unproven"))
    );
    assert_eq!(
        terminal.capture(None).await,
        Err(failure("capture_unavailable"))
    );
    assert_eq!(
        terminal.stop(None, DEADLINE).await,
        Err(failure("stop_unproven"))
    );
    assert_eq!(host.kills(), 0);
    assert_eq!(groups.signals(), Vec::new());
    Ok(())
}

/// Row 18: a real group holding only its unreaped zombie leader, with the host silent. The
/// table reads the zombie's birth equal to the record (Linux, and macOS after GREEN 5148), so
/// SIGTERM is sent and the group stays until the reap: present, and the stop is `Uncertain`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_holding_only_its_zombie_leader() -> Result<()> {
    let hub = hub().await?;
    let mut group = OwnGroup::spawn("sleep 0.5; exit 0");
    let bound = live_row(&hub.pool, group.record()).await?;
    let pid = u32::try_from(group.pgid())?;
    assert!(
        wait_for(|| exited_unreaped(pid).then_some(())).is_some(),
        "fixture: the leader exits and stays unreaped"
    );
    let host = Arc::new(FakeHost::silent());
    let terminal = port(&hub.pool, &host, Arc::new(System));

    assert_eq!(
        terminal.present(Some(&bound)).await,
        Ok(Held::Attempt(true))
    );
    assert_eq!(
        terminal.stop(Some(&bound), SHORT).await,
        Ok(Held::Attempt(StopOutcome::Uncertain))
    );
    assert!(
        member_alive(group.pgid()),
        "the zombie stays until its reap"
    );
    group.reap_leader();
    Ok(())
}

/// Whether this test's child `pid` has exited, asked with `WNOWAIT` so it stays unreaped.
/// The proof reads no process table.
fn exited_unreaped(pid: u32) -> bool {
    // id_t is u32 on Linux and macOS, the daemon's targets.
    let id: libc::id_t = pid;
    // SAFETY: an all-zero siginfo_t is a valid value for waitid to fill.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waitid on this test's own child; WNOWAIT leaves it unreaped and WNOHANG
    // returns at once.
    let answered = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    } == 0;
    answered && info.si_signo == libc::SIGCHLD
}
