//! Rows for the stop lane; its lane pair adds them.
//!
//! Group A (lane level, through `Lanes::build(..).receipt_sweep()`): the pending delivery-receipt
//! sweep a non-decision hook runs before its handler (py routes/mcp/hooks.py:458-462). The drain
//! settles only once armed, so the settling rows arm it through its recovery step first, as the
//! driver does when the hooks family owns the slot; the no-drain row pins the Unbound answer.

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, config_channel};
#[cfg(unix)]
use gobby_core::family::{FamilyContext, lifecycle::SpawnKind};
use gobby_core::hook_ledger::EpochScope;
#[cfg(unix)]
use gobby_core::recovery_step::{NativeRecoveryStep, StepInput};
#[cfg(unix)]
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes, SweepMode};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::hook_inbox_drain::HubInboxDrain;
#[cfg(unix)]
use gobby_daemon::hook_inbox_drain::{DispatchOutcome, ReplayBinding, ReplayDispatch};
#[cfg(unix)]
use gobby_daemon::hook_receipt_ack::{ReceiptAck, ReceiptAckOutcome};
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
#[cfg(unix)]
use serde_json::{Value, json};
#[cfg(unix)]
use uuid::Uuid;

use crate::hook_execution::{HUB, Hub, Logs, uuid};

#[cfg(unix)]
const RECEIPT: &str = "00000000-0000-4000-8000-00000000f401";
const SWEEP_FAILED: &str = "Pending delivery-receipt sweep failed";

/// The serve handles, with the hub inbox drain the row chooses.
fn handles(hub: &Hub, drain: Option<Arc<HubInboxDrain>>) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Ok(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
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
#[cfg(unix)]
struct NoReplays(Mutex<Vec<String>>);

#[cfg(unix)]
impl NoReplays {
    fn calls(&self) -> Vec<String> {
        self.0.lock().map(|calls| calls.clone()).unwrap_or_default()
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
type AckCall = (Uuid, Uuid, i32, String);

/// Records each acknowledgement and answers Committed.
#[derive(Default)]
#[cfg(unix)]
struct Acks(Mutex<Vec<AckCall>>);

#[cfg(unix)]
impl Acks {
    fn calls(&self) -> Vec<AckCall> {
        self.0.lock().map(|calls| calls.clone()).unwrap_or_default()
    }
}

#[cfg(unix)]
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
#[cfg(unix)]
struct Drain {
    _home: tempfile::TempDir,
    drain: Arc<HubInboxDrain>,
    replays: Arc<NoReplays>,
    acks: Arc<Acks>,
}

#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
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

// Group B, through the production door with the production lanes: live receipt settlement
// (H12), Stop retirement (A21), turn ends (A20, A23) and provider failures (M13, M15). Every row
// goes through `HookExecution::execute` with no lane override, so the receipt inbox is the stop
// lane's own binding. Pinned elsewhere:
// - M16 at the door: seat_order.rs, one composer hold per usage-limit StopFailure.
// - A26: lanes/compaction.rs, where a manual PreCompact sets awaiting_handoff.
// - The M14 worker shim (#26905 ruling): the lane row
//   a_resume_commits_its_row_before_it_asks_for_one_wake.
// - A19 has no row: AfterAgent routes to the agent lane (composer.rs:93), and no ingress
//   adapter emits it.

mod door {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use anyhow::Result;
    use gobby_core::admission::AgentClaims;
    use gobby_core::hook_ledger::EpochScope;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_daemon::front_door::hook_execution::lanes::Lanes;
    use serde_json::{Value, json};

    use crate::hook_execution::{
        Built, Delivery, EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, SESSION, allow,
        binding, codex_port, node, run,
    };

    const PRIOR: &str = "00000000-0000-4000-8000-00000000f501";
    const OTHER_RECEIPT: &str = "00000000-0000-4000-8000-00000000f502";
    const RELEASED: &str = "00000000-0000-4000-8000-00000000f503";
    const SETTLED: &str = "00000000-0000-4000-8000-00000000f504";
    const CARRIER: &str = "n-1767225600000-prior-carrier";
    const OTHER: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbb1";
    const OTHER_EXTERNAL: &str = "claude-external-other";
    const STAGED: &str = "synthetic_staged";
    /// The stored turn generation of the provider-failure row.
    const GENERATION: i64 = 8;

    /// The hook inbox ghook writes under the Gobby home (crates/ghook/src/transport.rs:109),
    /// owner-only as ghook makes it.
    fn hook_inbox(hub: &Hub) -> Result<PathBuf> {
        let inbox = hub.home.join("hooks").join("inbox");
        std::fs::create_dir_all(&inbox)?;
        #[cfg(unix)]
        std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o700))?;
        Ok(inbox)
    }

    fn admin(hub: &Hub) -> Result<postgres::Client> {
        connect_readwrite_without_grant(hub.database.url())
    }

    /// One receipt of `session` in `state`, carried by `carrier`, staging `STAGED`.
    fn receipt(hub: &Hub, receipt: &str, session: &str, carrier: &str, state: &str) -> Result<()> {
        let staged = json!({"session_variables": {STAGED: "applied"}});
        admin(hub)?.execute(
            "INSERT INTO hook_receipt_effects (receipt_id, original_envelope_id,
                 current_envelope_id, session_id, delivery_generation, state, staged_payload)
             VALUES ($1::text::uuid, $2, $2, $3::text::uuid, 1, $4, $5::text::jsonb)",
            &[&receipt, &carrier, &session, &state, &staged.to_string()],
        )?;
        Ok(())
    }

    /// The ACK ghook emits for the receipt into `inbox`; the next door pass settles it.
    fn ack(inbox: &Path, receipt: &str, carrier: &str) -> Result<()> {
        let body = json!({
            "schema_version": 1,
            "kind": "delivery-receipt",
            "receipt_id": receipt,
            "original_envelope_id": carrier,
            "delivery_generation": 1,
        });
        std::fs::write(
            inbox.join(format!("{carrier}.json")),
            serde_json::to_vec(&body)?,
        )?;
        Ok(())
    }

    fn state(hub: &Hub, receipt: &str) -> Result<String> {
        let row = admin(hub)?.query_one(
            "SELECT state FROM hook_receipt_effects WHERE receipt_id = $1::text::uuid",
            &[&receipt],
        )?;
        Ok(row.get(0))
    }

    /// The session's staged variable, if a receipt applied it.
    fn staged(hub: &Hub, session: &str) -> Result<Option<Value>> {
        let row = admin(hub)?.query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )?;
        let Some(row) = row else { return Ok(None) };
        let variables: Value = serde_json::from_str(&row.get::<_, String>(0))?;
        Ok(variables.get(STAGED).cloned())
    }

    fn status(hub: &Hub, session: &str) -> Result<Option<String>> {
        let row = admin(hub)?.query_one(
            "SELECT status FROM sessions WHERE id = $1::text::uuid",
            &[&session],
        )?;
        Ok(row.get(0))
    }

    /// Delivers one bound hook to the production door; true when its rule pass ran.
    fn deliver(hub: &Hub, delivery: Delivery) -> Result<bool> {
        let pass = Recorder::new(allow);
        let parts = Parts {
            codex: Some(codex_port(&Built::default())),
            ..Parts::with(&pass)
        };
        run(&binding(hub, parts), &delivery)?
            .map_err(|error| anyhow::anyhow!("door refused: {error:?}"))?;
        Ok(pass.seen().is_some())
    }

    fn input(hub: &Hub, machine: &str, event: &str, fields: Value) -> Value {
        let mut input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": machine,
            "hook_event_name": event,
        });
        if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
            input.extend(fields);
        }
        input
    }

    fn read_call() -> Value {
        json!({"tool_name": "Read", "tool_input": {"file_path": "README.md"}})
    }

    fn claude(hub: &Hub, hook_type: &'static str, event: &str, fields: Value) -> Delivery {
        Delivery::claude(hook_type, EpochScope::Local, input(hub, HUB, event, fields))
            .header(SESSION)
    }

    fn claude_hub() -> Result<Hub> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        Ok(hub)
    }

    /// H12 pin (security condition): the door's receipt inbox is the hook inbox ghook writes
    /// under the same Gobby home. RED: the stop lane binds no inbox.
    #[test]
    fn h12_the_receipt_inbox_is_the_hook_inbox_under_the_gobby_home() -> Result<()> {
        let hub = Hub::new(Some(HUB))?;
        let lanes = Lanes::build(super::handles(&hub, None)?, None);
        let expected = hub.home.join("hooks").join("inbox");
        assert_eq!(lanes.receipt_inbox(), Some(expected.as_path()));
        Ok(())
    }

    /// H12 (hook_manager.py:484-486): the next tool decision acknowledges the prior receipt
    /// whose ACK ghook emitted and applies its staged session variable, before the rule pass.
    /// RED: no inbox is bound, so the receipt stays prepared and nothing applies.
    #[test]
    #[cfg(unix)]
    fn h12_the_next_before_tool_acks_the_prior_receipt_and_applies_its_staged_effects() -> Result<()>
    {
        let hub = claude_hub()?;
        let inbox = hook_inbox(&hub)?;
        receipt(&hub, PRIOR, SESSION, CARRIER, "prepared")?;
        ack(&inbox, PRIOR, CARRIER)?;

        assert!(deliver(
            &hub,
            claude(&hub, "pre-tool-use", "PreToolUse", read_call())
        )?);
        assert_eq!(state(&hub, PRIOR)?, "acknowledged");
        assert_eq!(staged(&hub, SESSION)?, Some(json!("applied")));
        Ok(())
    }

    /// H12: a PermissionRequest is a tool decision too (py events.py:93 TOOL_DECISION_EVENTS),
    /// so it settles the prior receipt the same way. RED: no inbox is bound, and the door
    /// settles on BeforeTool only.
    #[test]
    #[cfg(unix)]
    fn h12_a_permission_request_settles_the_prior_receipt() -> Result<()> {
        let hub = claude_hub()?;
        let inbox = hook_inbox(&hub)?;
        receipt(&hub, PRIOR, SESSION, CARRIER, "prepared")?;
        ack(&inbox, PRIOR, CARRIER)?;

        deliver(
            &hub,
            claude(&hub, "permission-request", "PermissionRequest", read_call()),
        )?;
        assert_eq!(state(&hub, PRIOR)?, "acknowledged");
        assert_eq!(staged(&hub, SESSION)?, Some(json!("applied")));
        Ok(())
    }

    /// H12 guard: with no ACK in the inbox the receipt stays prepared and applies nothing.
    #[test]
    fn h12_an_unacked_prior_receipt_stays_prepared_and_applies_nothing() -> Result<()> {
        let hub = claude_hub()?;
        hook_inbox(&hub)?;
        receipt(&hub, PRIOR, SESSION, CARRIER, "prepared")?;

        assert!(deliver(
            &hub,
            claude(&hub, "pre-tool-use", "PreToolUse", read_call())
        )?);
        assert_eq!(state(&hub, PRIOR)?, "prepared");
        assert_eq!(staged(&hub, SESSION)?, None);
        Ok(())
    }

    /// H12 guard, the named non-tool negative: a Stop delivery is not a tool decision, so it
    /// never acknowledges a receipt, even one with an ACK waiting. Stop retires the receipt
    /// undelivered (A21) and applies nothing.
    #[test]
    fn h12_a_stop_delivery_settles_nothing() -> Result<()> {
        let hub = claude_hub()?;
        let inbox = hook_inbox(&hub)?;
        receipt(&hub, PRIOR, SESSION, CARRIER, "prepared")?;
        ack(&inbox, PRIOR, CARRIER)?;

        deliver(&hub, claude(&hub, "stop", "Stop", json!({})))?;
        assert_eq!(state(&hub, PRIOR)?, "terminal-undelivered");
        assert_eq!(staged(&hub, SESSION)?, None);
        Ok(())
    }

    /// H12 guard (security condition): a node's delivery never settles from the hub's own
    /// inbox, even with a matching ACK there. The node's pass runs, which shows preparation
    /// ran. It passes at RED because no inbox is bound; GREEN keeps it passing by settling
    /// only local deliveries. The hub proves no node CLI, so the node hook reaches the session
    /// as a verified run whose body names no conversation (the tool_attribution node pattern).
    #[test]
    fn h12_a_node_delivery_never_settles_from_the_hub_inbox() -> Result<()> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, NODE, "claude", PROJECT)?;
        let inbox = hook_inbox(&hub)?;
        receipt(&hub, PRIOR, SESSION, CARRIER, "prepared")?;
        ack(&inbox, PRIOR, CARRIER)?;

        let mut body = input(&hub, NODE, "PreToolUse", read_call());
        if let Value::Object(fields) = &mut body {
            fields.remove("session_id");
        }
        let mut delivery = Delivery::claude("pre-tool-use", node()?, body)
            .header(SESSION)
            .agent_run();
        delivery.agent = Some(AgentClaims {
            kind: "session".to_owned(),
            session_id: SESSION.to_owned(),
            project_id: PROJECT.to_owned(),
            machine_id: NODE.to_owned(),
            agent_run_id: Some("3c4d5e6f-7081-4923-8a4b-5c6d7e8f9013".to_owned()),
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        });
        assert!(deliver(&hub, delivery)?, "the node's pass ran");
        assert_eq!(state(&hub, PRIOR)?, "prepared");
        assert_eq!(staged(&hub, SESSION)?, None);
        Ok(())
    }

    /// A21 (_agent.py:606, hook_receipts.py:367-382): Stop retires the session's prepared and
    /// released receipts as terminal-undelivered and deletes its force-continue budgets. An
    /// acknowledged receipt and another session's rows are untouched.
    #[test]
    fn a21_stop_retires_staged_effects_and_force_continue_budgets() -> Result<()> {
        let hub = claude_hub()?;
        hub.session(OTHER, OTHER_EXTERNAL, HUB, "claude", PROJECT)?;
        receipt(&hub, PRIOR, SESSION, "n-a21-prepared", "prepared")?;
        receipt(&hub, RELEASED, SESSION, "n-a21-released", "released")?;
        receipt(&hub, SETTLED, SESSION, "n-a21-acknowledged", "acknowledged")?;
        receipt(&hub, OTHER_RECEIPT, OTHER, "n-a21-other", "prepared")?;
        admin(&hub)?.execute(
            "INSERT INTO hook_force_continue_budgets (session_id, execution_num, count)
             VALUES ($1::text::uuid, 1, 1), ($1::text::uuid, 2, 1), ($2::text::uuid, 1, 1)",
            &[&SESSION, &OTHER],
        )?;

        deliver(&hub, claude(&hub, "stop", "Stop", json!({})))?;
        assert_eq!(state(&hub, PRIOR)?, "terminal-undelivered");
        assert_eq!(state(&hub, RELEASED)?, "terminal-undelivered");
        assert_eq!(state(&hub, SETTLED)?, "acknowledged");
        assert_eq!(state(&hub, OTHER_RECEIPT)?, "prepared");
        let budgets: Vec<String> = admin(&hub)?
            .query(
                "SELECT session_id::text FROM hook_force_continue_budgets ORDER BY session_id",
                &[],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(budgets, [OTHER]);
        Ok(())
    }

    /// A20 (_agent.py:602): a Claude Stop ends the active turn, and the session goes idle.
    #[test]
    fn a20_a_stop_ends_the_active_turn_idle() -> Result<()> {
        let hub = claude_hub()?;
        assert_eq!(status(&hub, SESSION)?.as_deref(), Some("active"));
        deliver(&hub, claude(&hub, "stop", "Stop", json!({})))?;
        assert_eq!(status(&hub, SESSION)?.as_deref(), Some("idle"));
        Ok(())
    }

    /// A23 (_agent.py:679): a Codex Interrupt ends the turn as the user's interruption.
    #[test]
    fn a23_a_codex_interrupt_ends_the_turn_interrupted() -> Result<()> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
        let delivery = Delivery::claude(
            "Interrupt",
            EpochScope::Local,
            input(&hub, HUB, "Interrupt", json!({})),
        )
        .source("codex")
        .header(SESSION);
        deliver(&hub, delivery)?;
        assert_eq!(status(&hub, SESSION)?.as_deref(), Some("interrupted"));
        Ok(())
    }

    /// From the session's attention row: the provider failure's attempts, and whether it blocks.
    fn provider_failure(hub: &Hub) -> Result<(Option<i64>, bool)> {
        let row = admin(hub)?.query_one(
            "SELECT (payload -> 'turn_lifecycle' -> 'provider_error' ->> 'attempts')::bigint,
                    COALESCE(state = 'blocked' AND reason = 'provider_error', false)
             FROM attention_states WHERE entry_id = $1",
            &[&format!("session:{SESSION}")],
        )?;
        Ok((row.get(0), row.get(1)))
    }

    fn server_error(hub: &Hub) -> Delivery {
        claude(
            hub,
            "stop-failure",
            "StopFailure",
            json!({"error": "server_error"}),
        )
    }

    /// M13 (_misc.py:418): a retryable StopFailure records the provider failure as attempt
    /// one and raises no block.
    #[test]
    fn m13_a_retryable_stop_failure_records_attempt_one() -> Result<()> {
        let hub = claude_hub()?;
        deliver(&hub, server_error(&hub))?;
        assert_eq!(provider_failure(&hub)?, (Some(1), false));
        Ok(())
    }

    /// M15 (_misc.py:437, 446): a StopFailure past the resume limit (3) blocks the seat's
    /// attention on the provider error.
    #[test]
    fn m15_a_stop_failure_past_the_limit_blocks() -> Result<()> {
        let hub = claude_hub()?;
        let payload = json!({"turn_lifecycle": {
            "generation": GENERATION, "turn_state": "active", "provider_error": {
                "generation": GENERATION, "attempts": 3, "error_type": "server_error",
                "message": "Synthetic provider failure", "retryable": true
            }
        }});
        admin(&hub)?.execute(
            "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
             VALUES ($1, $2, $1, $3::text::jsonb)",
            &[
                &format!("session:{SESSION}"),
                &SESSION,
                &payload.to_string(),
            ],
        )?;
        deliver(&hub, server_error(&hub))?;
        let (attempts, blocked) = provider_failure(&hub)?;
        assert_eq!(attempts, Some(4));
        assert!(blocked, "past the limit the provider failure blocks");
        Ok(())
    }
}
