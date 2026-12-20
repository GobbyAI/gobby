//! Rows for the stop lane; its lane pair adds them.
//!
//! Group A (lane level, through `Lanes::build(..).receipt_sweep()`): the pending delivery-receipt
//! sweep a non-decision hook runs before its handler (py routes/mcp/hooks.py:458-462). The drain
//! settles only once armed, so the settling rows arm it through its recovery step first, as the
//! driver does when the hooks family owns the slot; the no-drain row pins the Unbound answer.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::lifecycle::SpawnKind;
use gobby_core::family::{ConfigEpoch, FamilyContext, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::recovery_step::{NativeRecoveryStep, StepInput};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes, SweepMode};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::hook_inbox_drain::{
    DispatchOutcome, HubInboxDrain, ReplayBinding, ReplayDispatch,
};
use gobby_daemon::hook_receipt_ack::{ReceiptAck, ReceiptAckOutcome};
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::hook_execution::{HUB, Hub, Logs, uuid};

const RECEIPT: &str = "00000000-0000-4000-8000-00000000f401";
const SWEEP_FAILED: &str = "Pending delivery-receipt sweep failed";

/// The serve handles, with the hub inbox drain the row chooses.
fn handles(hub: &Hub, drain: Option<Arc<HubInboxDrain>>) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Ok(LaneHandles {
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(hub.transcripts.clone()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain,
        coordinator: Arc::new(SessionCoordinator::default()),
        broker: BroadcastBroker::default(),
        hold_open_interactions: None,
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&hub.pool),
            || (chrono::Utc::now(), Instant::now()),
            |_frame| Box::pin(async {}),
        )),
    })
}

/// A replay dispatcher the sweep must never call: it settles acknowledgements only.
#[derive(Default)]
struct NoReplays(Mutex<Vec<String>>);

impl NoReplays {
    fn calls(&self) -> Vec<String> {
        self.0.lock().map(|calls| calls.clone()).unwrap_or_default()
    }
}

impl ReplayDispatch for NoReplays {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        _envelope: &'a Value,
        _binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        if let Ok(mut calls) = self.0.lock() {
            calls.push(envelope_id.to_owned());
        }
        Box::pin(async { DispatchOutcome::Settled })
    }
}

type AckCall = (Uuid, Uuid, i32, String);

/// Records each acknowledgement and answers Committed.
#[derive(Default)]
struct Acks(Mutex<Vec<AckCall>>);

impl Acks {
    fn calls(&self) -> Vec<AckCall> {
        self.0.lock().map(|calls| calls.clone()).unwrap_or_default()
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
        if let Ok(mut calls) = self.0.lock() {
            calls.push((
                hub_machine_id,
                receipt_id,
                delivery_generation,
                ack_envelope_id.to_owned(),
            ));
        }
        Box::pin(async {
            ReceiptAckOutcome::Committed {
                carrying_envelope_ids: Vec::new(),
            }
        })
    }
}

/// An armed hub inbox drain over `inbox`, whose home names the hub machine.
struct Drain {
    _home: tempfile::TempDir,
    drain: Arc<HubInboxDrain>,
    replays: Arc<NoReplays>,
    acks: Arc<Acks>,
}

impl Drain {
    /// Builds the drain and runs its recovery step once on `runtime`, which arms it.
    fn armed(runtime: &tokio::runtime::Runtime, hub: &Hub, inbox: PathBuf) -> Result<Self> {
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), HUB)?;
        let replays = Arc::new(NoReplays::default());
        let acks = Arc::new(Acks::default());
        let drain = Arc::new(HubInboxDrain::new(
            Arc::clone(&hub.pool),
            home.path().to_owned(),
            inbox,
            replays.clone(),
            acks.clone(),
        ));
        let input = StepInput {
            spawn: SpawnKind::FirstStart,
            restart_horizon_ms: 0,
            drain: None,
            outcome: None,
            barrier: None,
            barrier_complete: None,
        };
        runtime
            .block_on(drain.run(&FamilyContext::unconfigured(), input))
            .map_err(|error| anyhow::anyhow!("arming the receipt drain failed: {error:?}"))?;
        Ok(Self {
            _home: home,
            drain,
            replays,
            acks,
        })
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// Runs one sweep for a live hook on `runtime` under a captured log stream.
fn sweep_logged(
    runtime: &tokio::runtime::Runtime,
    lanes: &Lanes,
) -> Result<(anyhow::Result<()>, Logs)> {
    sweep_logged_in(runtime, lanes, SweepMode::Live)
}

/// Runs one sweep in `mode` on `runtime` under a captured log stream.
fn sweep_logged_in(
    runtime: &tokio::runtime::Runtime,
    lanes: &Lanes,
    mode: SweepMode,
) -> Result<(anyhow::Result<()>, Logs)> {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        runtime.block_on(lanes.receipt_sweep().sweep(&EpochScope::Local, mode))
    });
    Ok((outcome, logs))
}

/// Writes one pending delivery receipt named `ack_id` into `inbox` and returns its path.
fn put_receipt(inbox: &Path, ack_id: &str) -> Result<PathBuf> {
    let path = inbox.join(format!("{ack_id}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "kind": "delivery-receipt",
            "receipt_id": RECEIPT,
            "original_envelope_id": "n-1767225600000-sweep-original",
            "delivery_generation": 1,
        }))?,
    )?;
    Ok(path)
}

/// Holds the drain lock a pass takes, as another pass would, until the file drops.
fn hold_drain_lock(inbox: &Path) -> Result<std::fs::File> {
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.join(".drain.lock"))?;
    // SAFETY: the descriptor is valid for the call; the lock lasts until the file is dropped.
    let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    anyhow::ensure!(locked == 0, "the test could not take the drain lock");
    Ok(lock)
}

fn failures(logs: &Logs) -> Vec<String> {
    logs.lines()
        .into_iter()
        .filter(|line| line.contains(SWEEP_FAILED))
        .collect()
}

/// A4 pin: with no drain bound (C4 not landed), the sweep does nothing and logs nothing. This
/// is the Unbound answer and the door's answer today, so the row passes before and after L3a.
#[test]
fn a_sweep_without_a_drain_does_nothing() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let lanes = Lanes::build(handles(&hub, None)?, None);
    let (outcome, logs) = sweep_logged(&runtime()?, &lanes)?;
    outcome?;
    assert!(failures(&logs).is_empty(), "{:?}", logs.lines());
    Ok(())
}

/// A4 / R4: a live non-decision hook settles every pending delivery-receipt
/// acknowledgement in the hub inbox, for any session, before its handler, and replays no hook
/// envelope (py hooks/inbox.py consume_pending_delivery_receipts).
#[test]
fn a_live_sweep_settles_every_pending_receipt_ack() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let runtime = runtime()?;
    let inbox = tempfile::tempdir()?;
    let drain = Drain::armed(&runtime, &hub, inbox.path().to_owned())?;
    let ack_id = "n-1767225660001-sweep-ack";
    put_receipt(inbox.path(), ack_id)?;
    let lanes = Lanes::build(handles(&hub, Some(Arc::clone(&drain.drain)))?, None);

    let (outcome, logs) = sweep_logged(&runtime, &lanes)?;
    outcome?;
    assert_eq!(
        drain.acks.calls(),
        vec![(uuid(HUB)?, uuid(RECEIPT)?, 1, ack_id.to_owned())],
        "{:?}",
        logs.lines()
    );
    assert!(
        drain.replays.calls().is_empty(),
        "{:?}",
        drain.replays.calls()
    );
    assert!(failures(&logs).is_empty(), "{:?}", logs.lines());
    Ok(())
}

/// A4: a sweep that fails only logs Python's warning, once, with no content, and the hook goes
/// on (py hooks.py:459-462). The inbox becomes a regular file after arming, so settling fails.
#[test]
fn a_failed_sweep_only_logs() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let runtime = runtime()?;
    let scratch = tempfile::tempdir()?;
    let inbox = scratch.path().join("inbox");
    std::fs::create_dir(&inbox)?;
    let drain = Drain::armed(&runtime, &hub, inbox.clone())?;
    std::fs::remove_dir_all(&inbox)?;
    std::fs::write(&inbox, b"not a directory")?;
    let lanes = Lanes::build(handles(&hub, Some(Arc::clone(&drain.drain)))?, None);

    let (outcome, logs) = sweep_logged(&runtime, &lanes)?;
    outcome?;
    let warned = failures(&logs);
    assert_eq!(warned.len(), 1, "{:?}", logs.lines());
    assert!(
        warned.iter().all(|line| line.contains("WARN")),
        "{warned:?}"
    );
    assert!(drain.acks.calls().is_empty(), "{:?}", drain.acks.calls());
    Ok(())
}

/// A4: the sweep mode picks the drain's lock wait. A replayed hook runs inside a pass, so under
/// a held drain lock its sweep tries once, returns at once, settles nothing and logs nothing. A
/// live hook's sweep waits for the lock and settles once the holder lets go.
#[test]
fn a_replay_sweep_never_waits_on_a_held_drain_lock() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let runtime = runtime()?;
    let inbox = tempfile::tempdir()?;
    let drain = Drain::armed(&runtime, &hub, inbox.path().to_owned())?;
    let ack_id = "n-1767225660002-sweep-ack";
    let receipt = put_receipt(inbox.path(), ack_id)?;
    let lanes = Lanes::build(handles(&hub, Some(Arc::clone(&drain.drain)))?, None);
    let lock = hold_drain_lock(inbox.path())?;

    let started = Instant::now();
    let (outcome, logs) = sweep_logged_in(&runtime, &lanes, SweepMode::Replay)?;
    outcome?;
    assert!(started.elapsed() < Duration::from_secs(1), "one try only");
    assert!(logs.lines().is_empty(), "{:?}", logs.lines());
    assert!(drain.acks.calls().is_empty(), "{:?}", drain.acks.calls());
    assert!(receipt.exists());

    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(lock);
    });
    let (outcome, logs) = sweep_logged(&runtime, &lanes)?;
    outcome?;
    release
        .join()
        .map_err(|_| anyhow::anyhow!("the lock holder panicked"))?;
    // One try under the held lock would settle nothing, so this ack shows the sweep waited.
    assert_eq!(
        drain.acks.calls(),
        vec![(uuid(HUB)?, uuid(RECEIPT)?, 1, ack_id.to_owned())],
        "{:?}",
        logs.lines()
    );
    assert!(!receipt.exists());
    Ok(())
}
