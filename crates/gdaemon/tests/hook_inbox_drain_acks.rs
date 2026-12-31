//! Receipt settlement outside a pass (`HubInboxDrain::settle_acks`) and the drain's dormant
//! registration (C4 #26904).
//!
//! The drain settles nothing until the recovery driver has run its step, which the driver does
//! only when the hooks family owns `RecoverySlot::HookInboxDrain` (R23319-C4ARM-1bc4bce4). These
//! rows arm a drain the way the driver does, by running its `NativeRecoveryStep`. The driver's
//! own refusal to run a registered step under Proxy, Compare or an inactive cut is pinned by
//! `proxy_compare_and_inactive_cut_keep_python_owner` (lifecycle/backend/ownership_tests.rs).
//! A live hook never reaches the native door under Compare: a write is proxied once with no
//! native leg (front_door/routes/compare_leg.rs:32-35).
//!
//! Named difference: a live acknowledgment that arrives before the step's first run is not
//! settled; its receipt stays in the inbox, and the step's pass settles it.

use super::*;
#[cfg(unix)]
use gobby_core::{
    family::lifecycle::SpawnKind,
    recovery_step::{NativeRecoveryStep, StepInput},
};
use gobby_core::{
    family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel},
    recovery_step::{RecoveryRegistry, RecoverySlot},
};
use gobby_daemon::{
    hook_inbox_drain::AckWait,
    hook_receipt_ack::HubReceiptAck,
    lifecycle::ownership::{OWNER_TABLE, OwnerKey},
};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::time::Instant;

#[cfg(unix)]
const BARRIER_BUDGET: Duration = Duration::from_secs(5);
const BARRIER_POLL: Duration = Duration::from_millis(50);

/// A drain over `inbox` with a recorded dispatcher, so every row can pin that no hook ran.
fn drain(hub: &Hub, inbox: &Inbox, acks: Arc<Acks>) -> (HubInboxDrain, Arc<Dispatches>) {
    let dispatch = Arc::new(Dispatches::default());
    let drain = HubInboxDrain::new(
        hub.pool.clone(),
        inbox.home(),
        inbox.path(),
        dispatch.clone(),
        acks,
    );
    (drain, dispatch)
}

/// Runs the drain's recovery step once, as the driver does when the hooks family owns the slot.
#[cfg(unix)]
fn arm(runtime: &tokio::runtime::Runtime, drain: &HubInboxDrain) {
    let context = FamilyContext::unconfigured();
    let input = StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: HORIZON_MS,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    };
    runtime
        .block_on(drain.run(&context, input))
        .expect("the step runs");
}

#[cfg(unix)]
fn hold_drain_lock(inbox: &Inbox) -> fs::File {
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.path().join(".drain.lock"))
        .unwrap();
    // SAFETY: the descriptor is valid for the call; the lock lasts until the file is dropped.
    let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "the test holds the drain lock");
    lock
}

fn committed(carriers: &[&str]) -> Arc<Acks> {
    Acks::answering(ReceiptAckOutcome::Committed {
        carrying_envelope_ids: carriers.iter().map(|&id| id.to_owned()).collect(),
    })
}

fn settle(runtime: &tokio::runtime::Runtime, drain: &HubInboxDrain, wait: AckWait) -> usize {
    runtime
        .block_on(drain.settle_acks(wait))
        .expect("settle_acks returns")
}

/// P0 (condition P-a): no owner-table row gives the slot to the hooks family, so registration
/// stays dormant even with a registry in the context.
#[test]
fn registration_stays_dormant_without_an_owner_row() {
    let Some(hub) = hub() else { return };
    let inbox = Inbox::new();
    let registry = RecoveryRegistry::default();
    let mut extensions = Extensions::new();
    extensions.insert(registry.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(hub.pool.clone()),
        config,
        home: inbox.home(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let registered = HubInboxDrain::register(
        &context,
        Arc::new(Dispatches::default()),
        Arc::new(HubReceiptAck::new(hub.pool.clone())),
    );
    assert!(registered.is_none(), "no owner row, no registration");
    assert!(registry.freeze().is_empty(), "nothing is registered");
}

/// P2: the owner table declares one hooks-family recovery row for the drain slot.
#[test]
fn the_owner_table_gives_the_drain_slot_to_hooks() {
    let slot = OwnerKey::Recovery(RecoverySlot::HookInboxDrain);
    let owners: Vec<_> = OWNER_TABLE
        .iter()
        .filter(|row| row.keys.contains(&slot))
        .map(|row| row.family)
        .collect();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0], "hooks");
}

/// P1 (condition P-b): an unarmed drain settles nothing, under either wait, and returns before
/// it takes the lock: a held lock does not make a live settlement wait.
#[test]
fn an_unarmed_drain_settles_nothing_before_any_lock() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let ack = live_id("unarmed");
    let path = inbox.put(&ack, &receipt("n-1-original"));
    let bytes = fs::read(&path).unwrap();
    #[cfg(unix)]
    let before = inode(&path);
    let acks = committed(&[]);
    let (drain, dispatch) = drain(&hub, &inbox, acks.clone());
    #[cfg(unix)]
    let lock = hold_drain_lock(&inbox);
    for wait in [AckWait::Live, AckWait::Replay] {
        let started = Instant::now();
        assert_eq!(settle(&runtime, &drain, wait), 0, "{wait:?}");
        assert!(
            started.elapsed() < BARRIER_POLL,
            "{wait:?}: no lock attempt"
        );
    }
    #[cfg(unix)]
    drop(lock);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    #[cfg(unix)]
    assert_eq!(inode(&path), before);
    assert!(acks.calls.lock().unwrap().is_empty(), "no query");
    assert!(dispatch.calls.lock().unwrap().is_empty());
    assert!(!processed(&runtime, &inbox, &ack));
}

/// P4: a live acknowledgment before the step's first run is left for the pass, which settles it.
#[test]
fn a_live_ack_before_the_first_run_is_left_for_the_pass() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let ack = live_id("early");
    let path = inbox.put(&ack, &receipt("n-1-original"));
    let acks = committed(&[]);
    let (drain, _) = drain(&hub, &inbox, acks.clone());
    assert_eq!(settle(&runtime, &drain, AckWait::Live), 0);
    assert!(path.exists(), "the receipt stays for the pass");
    assert!(acks.calls.lock().unwrap().is_empty());
    #[cfg(unix)]
    {
        arm(&runtime, &drain);
        assert!(!path.exists(), "the step's pass settles it");
        assert!(processed(&runtime, &inbox, &ack));
    }
}

/// P3 and E+: once the step has run, a receipt minted for that delivery and the hub is acked
/// and consumed, under either wait.
#[test]
#[cfg(unix)]
fn an_armed_drain_settles_a_committed_receipt() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let carrier = residue_id("carrier");
    for wait in [AckWait::Live, AckWait::Replay] {
        let inbox = Inbox::new();
        let acks = committed(&[&carrier]);
        let (drain, dispatch) = drain(&hub, &inbox, acks.clone());
        arm(&runtime, &drain);
        let ack = live_id("armed");
        let path = inbox.put(&ack, &receipt(&carrier));
        assert_eq!(settle(&runtime, &drain, wait), 1, "{wait:?}");
        assert!(!path.exists(), "{wait:?}: the receipt is consumed");
        assert_eq!(
            *acks.calls.lock().unwrap(),
            vec![(uuid(HUB), uuid(RECEIPT), 1, ack.clone())],
            "{wait:?}: acked once for the hub machine"
        );
        assert!(processed(&runtime, &inbox, &ack), "{wait:?}");
        assert!(processed(&runtime, &inbox, &carrier), "{wait:?}");
        assert!(dispatch.calls.lock().unwrap().is_empty(), "{wait:?}");
    }
}

/// E (#27167): a refused receipt, one minted for another delivery or machine, stays unmarked
/// (ruling 682211bb). It moves to quarantine with one named log event that carries no receipt
/// id or path, so a later settlement does not retry it.
#[test]
#[cfg(unix)]
fn an_armed_drain_quarantines_a_refused_receipt_once() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    for wait in [AckWait::Live, AckWait::Replay] {
        let inbox = Inbox::new();
        let acks = Acks::answering(ReceiptAckOutcome::Refused);
        let (drain, _) = drain(&hub, &inbox, acks.clone());
        arm(&runtime, &drain);
        let ack = live_id("refused");
        let path = inbox.put(&ack, &receipt("n-1-original"));
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let settled =
            tracing::subscriber::with_default(subscriber, || settle(&runtime, &drain, wait));
        assert_eq!(settled, 0, "{wait:?}: a refusal consumes nothing");
        assert_eq!(
            acks.calls.lock().unwrap().len(),
            1,
            "{wait:?}: the refusal came from the ack"
        );
        assert!(
            !path.exists(),
            "{wait:?}: the refused receipt left the inbox"
        );
        assert!(!processed(&runtime, &inbox, &ack), "{wait:?}: never marked");
        assert_eq!(
            quarantined_copies(&inbox, &ack),
            ["receipt_refused"],
            "{wait:?}"
        );
        let refusals: Vec<String> = logs
            .lines()
            .into_iter()
            .filter(|line| line.contains("hook_receipt_refused"))
            .collect();
        assert_eq!(
            refusals.len(),
            1,
            "{wait:?}: one refusal event: {refusals:?}"
        );
        let line = &refusals[0];
        assert!(
            line.contains("WARN") && line.contains(&ack),
            "{wait:?}: {line}"
        );
        assert!(!line.contains(RECEIPT), "{wait:?}: no receipt id: {line}");
        let inbox_path = inbox.path().display().to_string();
        assert!(!line.contains(&inbox_path), "{wait:?}: no path: {line}");
        assert_eq!(settle(&runtime, &drain, wait), 0, "{wait:?}");
        assert_eq!(
            acks.calls.lock().unwrap().len(),
            1,
            "{wait:?}: a later settlement does not retry it"
        );
    }
}

/// E2: only receipts are touched. Hook envelopes and an invalid file stay byte-identical and no
/// hook is dispatched, under either wait.
#[test]
#[cfg(unix)]
fn settlement_leaves_every_other_file_byte_identical() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    for wait in [AckWait::Live, AckWait::Replay] {
        let inbox = Inbox::new();
        let (drain, dispatch) = drain(&hub, &inbox, committed(&[]));
        arm(&runtime, &drain);
        let others = [
            inbox.put(&residue_id("hook"), &hook(LOCAL)),
            inbox.put(&live_id("hook"), &hook(LOCAL_TWO)),
            inbox.put(&live_id("invalid"), &json!({"schema_version": 1})),
        ];
        let before: Vec<_> = others.iter().map(|path| fs::read(path).unwrap()).collect();
        let ack = inbox.put(&live_id("ack"), &receipt("n-1-original"));
        assert_eq!(settle(&runtime, &drain, wait), 1, "{wait:?}");
        assert!(!ack.exists(), "{wait:?}");
        let after: Vec<_> = others.iter().map(|path| fs::read(path).unwrap()).collect();
        assert_eq!(after, before, "{wait:?}");
        assert!(dispatch.calls.lock().unwrap().is_empty(), "{wait:?}");
        assert!(inbox.quarantined().is_empty(), "{wait:?}");
    }
}

/// F1: a live settlement waits for a pass's lock and settles once the lock is released.
#[test]
#[cfg(unix)]
fn a_live_settlement_waits_for_the_lock_within_the_budget() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (drain, _) = drain(&hub, &inbox, committed(&[]));
    arm(&runtime, &drain);
    let path = inbox.put(&live_id("waited"), &receipt("n-1-original"));
    let lock = hold_drain_lock(&inbox);
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + BARRIER_BUDGET;
        let settling = drain.settle_acks(AckWait::Live);
        tokio::pin!(settling);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut settling)
                .await
                .is_err(),
            "settlement must wait while the lock is held"
        );
        drop(lock);
        let settled = tokio::time::timeout_at(deadline, settling)
            .await
            .expect("settlement finishes within the budget")
            .expect("settlement succeeds after the lock is released");
        assert_eq!(settled, 1);
    });
    assert!(!path.exists());
}

/// The fixed text a live settlement logs when its budget runs out (security K3).
#[cfg(unix)]
const BUDGET_EXPIRED: &str =
    "hub hook drain: live acknowledgments left for the next pass at the barrier budget";

/// Collects formatted log lines.
#[derive(Clone, Default)]
#[cfg(unix)]
struct Logs(Arc<Mutex<Vec<u8>>>);

#[cfg(unix)]
impl Logs {
    fn lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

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

/// F2 and G-logs: past the budget a live settlement settles nothing, the receipt stays, and the
/// one log line is the fixed text, with no session, path, delivery id or receipt id. The log is
/// written by `settle_acks` itself, on the thread that awaits it.
#[test]
#[cfg(unix)]
fn a_live_settlement_past_the_budget_settles_nothing() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let acks = committed(&[]);
    let (drain, _) = drain(&hub, &inbox, acks.clone());
    arm(&runtime, &drain);
    let id = live_id("expired");
    let path = inbox.put(&id, &receipt("n-1-original"));
    let before = inode(&path);
    let lock = hold_drain_lock(&inbox);
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let started = Instant::now();
    let settled =
        tracing::subscriber::with_default(subscriber, || settle(&runtime, &drain, AckWait::Live));
    let elapsed = started.elapsed();
    drop(lock);
    assert_eq!(settled, 0);
    assert!(elapsed >= BARRIER_BUDGET, "it waited the whole budget");
    assert_eq!(inode(&path), before);
    assert!(acks.calls.lock().unwrap().is_empty());
    let lines = logs.lines();
    assert_eq!(lines.len(), 1, "logged once: {lines:?}");
    let line = &lines[0];
    assert!(
        line.contains("INFO") && line.contains("gobby.hooks:"),
        "{line}"
    );
    assert!(
        line.ends_with(BUDGET_EXPIRED),
        "the fixed text, no fields: {line}"
    );
    let inbox_path = inbox.path().display().to_string();
    for secret in [id.as_str(), RECEIPT, HUB, inbox_path.as_str()] {
        assert!(!line.contains(secret), "the log names no {secret}");
    }
}

/// F3: a replay's settlement tries the lock once and returns at once when a pass holds it.
#[test]
#[cfg(unix)]
fn a_replay_settlement_under_a_held_lock_returns_at_once() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let acks = committed(&[]);
    let (drain, _) = drain(&hub, &inbox, acks.clone());
    arm(&runtime, &drain);
    let path = inbox.put(&live_id("held"), &receipt("n-1-original"));
    let lock = hold_drain_lock(&inbox);
    let started = Instant::now();
    assert_eq!(settle(&runtime, &drain, AckWait::Replay), 0);
    assert!(started.elapsed() < Duration::from_secs(1), "one try only");
    drop(lock);
    assert!(path.exists());
    assert!(acks.calls.lock().unwrap().is_empty());
}

/// Commits each receipt, and writes one more receipt into the inbox during the first ack: after
/// that settlement listed the inbox.
#[cfg(unix)]
struct WritesDuringAck {
    late: (PathBuf, Vec<u8>),
    calls: Mutex<Vec<String>>,
}

#[cfg(unix)]
impl ReceiptAck for WritesDuringAck {
    fn acknowledge<'a>(
        &'a self,
        _hub_machine_id: Uuid,
        _receipt_id: Uuid,
        _delivery_generation: i32,
        ack_envelope_id: &'a str,
    ) -> BoxFut<'a, ReceiptAckOutcome> {
        let mut calls = self.calls.lock().unwrap();
        if calls.is_empty() {
            fs::write(&self.late.0, &self.late.1).unwrap();
        }
        calls.push(ack_envelope_id.to_owned());
        Box::pin(async {
            ReceiptAckOutcome::Committed {
                carrying_envelope_ids: Vec::new(),
            }
        })
    }
}

/// F4: a settlement consumes the receipts it listed; one written after its listing is left for
/// the next call.
#[test]
#[cfg(unix)]
fn a_receipt_written_after_the_listing_waits_for_the_next_settlement() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (first, late) = (live_id("first"), live_id("late"));
    let acks = Arc::new(WritesDuringAck {
        late: (
            inbox.file(&late),
            serde_json::to_vec(&receipt("n-1-original")).unwrap(),
        ),
        calls: Mutex::default(),
    });
    let drain = HubInboxDrain::new(
        hub.pool.clone(),
        inbox.home(),
        inbox.path(),
        Arc::new(Dispatches::default()),
        acks.clone(),
    );
    arm(&runtime, &drain);
    let first_path = inbox.put(&first, &receipt("n-1-original"));
    assert_eq!(settle(&runtime, &drain, AckWait::Replay), 1);
    assert!(!first_path.exists());
    assert!(inbox.file(&late).exists(), "written after the listing");
    assert_eq!(settle(&runtime, &drain, AckWait::Replay), 1);
    assert!(!inbox.file(&late).exists());
    assert_eq!(*acks.calls.lock().unwrap(), vec![first, late]);
}
