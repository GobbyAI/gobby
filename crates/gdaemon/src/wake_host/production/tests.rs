//! The production adapters over real inputs: a transcript on disk, a ledger snapshot, a scripted
//! process table and the serve route slot.

use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use futures_util::future::BoxFuture;
use gobby_agents::host::ForegroundProcess;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::table::{EnvironmentMatch, TerminalFacts};
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::leases::{
    Backend as ViewerBackend, FocusObserver, LifecycleEvent, Registry, Requester, Viewer,
};
use gobby_terminals::native_seat::{ProbeError, SeatProbe};
use gobby_terminals::repository::{Backend, Ownership, State, Terminal};
use gobby_terminals::write::verified_submit::{ComposerProbe, ComposerState};
use gobby_terminals::write::{Coordinator, Runtimes};
use gobby_terminals::write_api::{Route, TokenSlot};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use super::super::tests::{Hub, LOCAL, NODE, PROJECT, id};
use super::{
    LedgerProbe, PaneForeground, SeatForeground, SlotRoute, TerminalRoute, TranscriptTurn,
    TurnProbe, load_ledger,
};
use crate::state::TerminalRouteSlot;

/// The recorded CLI's pid and start time in every fixture terminal context.
const PID: u32 = 4242;
const STARTED: f64 = 1_700_000_000.0;

/// A terminal row as the repository reads it, bound to `session`.
fn terminal(id: Uuid, session: Option<Uuid>) -> Terminal {
    let now = Utc::now();
    Terminal {
        id,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Live,
        spawn_key: None,
        machine_id: LOCAL,
        project_id: PROJECT,
        session_id: session,
        agent_run_id: None,
        locator: None,
        locator_key: None,
        title: None,
        host_epoch: Some("fixture".into()),
        rows: None,
        cols: None,
        attempt_generation: 0,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!([]),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    }
}

async fn transcript_row(hub: &Hub, session: Uuid, source: &str, path: &Path) -> Result<()> {
    hub.session(session, "active", 0, "terminal", None).await?;
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET source = $2, transcript_path = $3 WHERE id = $1",
            &[&session, &source, &path.to_string_lossy().as_ref()],
        )
        .await?;
    Ok(())
}

fn append(path: &Path, record: &Value) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{record}")?;
    Ok(())
}

/// Python's `_transcript_turn_open` through the provider-aware observer: a claude turn in flight
/// reads open until its duration record settles it; a source that records no turn reads closed;
/// a path outside the source's folder reads unknown.
#[tokio::test]
async fn the_turn_probe_reads_the_session_transcript() -> Result<()> {
    let hub = Hub::with(|_| None).await?;
    let home = tempfile::tempdir()?;
    let folder = home.path().join(".claude/projects/fixture");
    std::fs::create_dir_all(&folder)?;
    let transcript = folder.join("turn.jsonl");
    append(
        &transcript,
        &json!({"type": "user", "message": {"role": "user", "content": "go"}}),
    )?;
    // A valid open turn outside the claude folder, which only the folder fence refuses.
    let stray = home.path().join("turn.jsonl");
    std::fs::copy(&transcript, &stray)?;
    let (claude, droid, outside, foreign) = (id(1), id(2), id(3), id(5));
    transcript_row(&hub, claude, "claude", &transcript).await?;
    transcript_row(&hub, droid, "droid", &transcript).await?;
    transcript_row(&hub, outside, "claude", &stray).await?;
    // Another machine's row naming the valid in-folder open turn, which only the machine fence
    // refuses.
    transcript_row(&hub, foreign, "claude", &transcript).await?;
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET machine_id = $2 WHERE id = $1",
            &[&foreign, &NODE],
        )
        .await?;
    let probe = TranscriptTurn::new(
        Arc::clone(&hub.pool),
        LOCAL,
        home.path().to_owned(),
        watch::channel(ConfigEpoch::unpublished()).1,
    );

    assert_eq!(probe.turn_open(claude).await, Some(true));
    assert_eq!(probe.turn_open(outside).await, None, "outside the folder");
    assert_eq!(
        probe.turn_open(foreign).await,
        None,
        "another machine's row"
    );
    append(
        &transcript,
        &json!({"type": "system", "subtype": "turn_duration"}),
    )?;
    assert_eq!(probe.turn_open(claude).await, Some(false));
    assert_eq!(probe.turn_open(droid).await, Some(false));
    assert_eq!(probe.turn_open(outside).await, None);
    assert_eq!(probe.turn_open(id(4)).await, None, "no session row");
    Ok(())
}

/// The ledger answers the composer for delivery: a live clean entry reads empty; a loaded
/// snapshot waits for its subscription and reads unconfirmed; a missing file reads untracked; a
/// corrupt file fails closed. Nothing is written back.
#[tokio::test]
async fn the_ledger_probe_reads_the_snapshot_for_delivery() -> Result<()> {
    let pane = terminal(id(10), None);
    let key = pane.id.to_string();
    let mut live = ComposerLedger::default();
    live.record_spawn(&key, "fixture");
    let probe = LedgerProbe(Arc::new(Mutex::new(live)));
    assert!(matches!(probe.read(&pane).await, ComposerState::Empty));

    let home = tempfile::tempdir()?;
    let snapshot = home.path().join("runtime/composer_ledger.json");
    std::fs::create_dir_all(home.path().join("runtime"))?;
    let mut saved = ComposerLedger::default();
    saved.record_spawn(&key, "fixture");
    saved.save(&snapshot)?;
    let saved_bytes = std::fs::read(&snapshot)?;
    let loaded = load_ledger(home.path());
    assert_eq!(
        loaded.read_for_delivery(&key),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    assert!(matches!(
        LedgerProbe(Arc::new(Mutex::new(loaded))).read(&pane).await,
        ComposerState::Unreadable
    ));
    assert_eq!(std::fs::read(&snapshot)?, saved_bytes, "never saved back");

    let empty = tempfile::tempdir()?;
    assert_eq!(
        load_ledger(empty.path()).read_for_delivery(&key),
        ComposerRead::Blocked(BlockReason::Untracked)
    );
    std::fs::write(&snapshot, b"{not json")?;
    assert_eq!(
        load_ledger(home.path()).read_for_delivery(&key),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    Ok(())
}

fn launched_prompt_target() -> crate::hub_launch::composition::LaunchIdentity {
    crate::hub_launch::composition::LaunchIdentity {
        attempt_id: id(100),
        machine_id: LOCAL,
        project_id: PROJECT,
        run_id: id(103),
        child_session_id: id(104),
        parent_session_id: id(105),
        terminal_id: Some(id(106)),
    }
}

#[tokio::test]
async fn launch_prompt_requires_the_exact_authenticated_start_for_the_empty_terminal() {
    let launch = launched_prompt_target();
    let pane = terminal(id(106), Some(launch.child_session_id));
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(&pane.id.to_string(), "fixture");
    let probe = LedgerProbe(Arc::new(Mutex::new(ledger)));

    assert!(!probe.launch_prompt_ready(&launch, None, &pane).await);
    let mut start = launch.clone();
    start.run_id = id(203);
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&start), &pane)
            .await
    );
    start = launch.clone();
    start.terminal_id = Some(id(206));
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&start), &pane)
            .await
    );
    start = launch.clone();
    start.child_session_id = id(204);
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&start), &pane)
            .await
    );
    start = launch.clone();
    start.attempt_id = id(200);
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&start), &pane)
            .await
    );
    start = launch.clone();
    start.machine_id = id(101);
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&start), &pane)
            .await
    );
    start = launch.clone();
    start.project_id = id(102);
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&start), &pane)
            .await
    );
    assert!(
        probe
            .launch_prompt_ready(&launch, Some(&launch), &pane)
            .await
    );
}

#[tokio::test]
async fn launch_prompt_rechecks_the_real_composer_at_dispatch() {
    use gobby_terminals::write::{Kind, Origin, Step};

    let launch = launched_prompt_target();
    let pane = terminal(id(106), Some(launch.child_session_id));
    let key = pane.id.to_string();
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(&key, "fixture");
    let probe = LedgerProbe(Arc::new(Mutex::new(ledger)));
    let was_ready = probe
        .launch_prompt_ready(&launch, Some(&launch), &pane)
        .await;

    let _ = probe.0.lock().await.observe_write(
        &key,
        Origin::Operator,
        &Step {
            kind: Kind::Text,
            payload: "operator draft".into(),
            submit: false,
        },
        true,
        1.0,
    );
    assert!(matches!(
        probe.0.lock().await.read_for_delivery(&key),
        ComposerRead::Draft { .. }
    ));
    assert!(matches!(probe.read(&pane).await, ComposerState::Unreadable));
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&launch), &pane)
            .await
    );
    probe.0.lock().await.block(&key, BlockReason::Gap);
    assert!(matches!(probe.read(&pane).await, ComposerState::Unreadable));
    assert!(
        !probe
            .launch_prompt_ready(&launch, Some(&launch), &pane)
            .await
    );
    assert!(
        was_ready,
        "a verified empty composer must allow initial dispatch"
    );
}

/// One recorded CLI process with a scripted name.
struct ScriptedSeat {
    name: Result<String, ProbeError>,
}

impl SeatProbe for ScriptedSeat {
    fn start_time(&self, pid: u32) -> Result<f64, ProbeError> {
        (pid == PID).then_some(STARTED).ok_or(ProbeError::Gone)
    }

    fn name(&self, _pid: u32) -> Result<String, ProbeError> {
        self.name.clone()
    }

    fn argv_has(&self, _pid: u32, _argument: &str) -> Result<bool, ProbeError> {
        Ok(false)
    }

    fn environment_match(&self, _pid: u32, _name: &str, _expected: &str) -> EnvironmentMatch {
        EnvironmentMatch::Unreadable
    }

    fn environment_value(&self, _pid: u32, _name: &str) -> Result<Option<String>, ProbeError> {
        Ok(None)
    }

    fn ancestors(&self, _pid: u32) -> Result<Vec<u32>, ProbeError> {
        Ok(Vec::new())
    }

    fn terminal_facts(&self, _pid: u32) -> Result<TerminalFacts, ProbeError> {
        Ok(TerminalFacts {
            pgid: PID,
            foreground_group: Some(PID),
            tty: None,
        })
    }
}

/// The pane's foreground is the session's own CLI only when its recorded process owns the
/// terminal and carries the session's source name. Any other answer is unconfirmed.
#[tokio::test]
async fn the_seat_foreground_confirms_only_the_sessions_cli() -> Result<()> {
    let hub = Hub::with(|_| None).await?;
    let (seated, unseated) = (id(20), id(21));
    let context = json!({"parent_pid": PID, "parent_create_time": STARTED});
    hub.session(seated, "idle", 0, "terminal", Some(context))
        .await?;
    hub.session(unseated, "idle", 0, "terminal", None).await?;
    let foreground = |name: Result<&str, ProbeError>| {
        SeatForeground::new(
            Arc::clone(&hub.pool),
            Arc::new(ScriptedSeat {
                name: name.map(str::to_owned),
            }),
        )
    };
    let pane = terminal(id(22), Some(seated));

    assert!(matches!(
        foreground(Ok("codex")).foreground(&pane).await,
        ForegroundProcess::AgentCli
    ));
    assert!(matches!(
        foreground(Ok("zsh")).foreground(&pane).await,
        ForegroundProcess::Unconfirmed
    ));
    assert!(matches!(
        foreground(Err(ProbeError::Unreadable))
            .foreground(&pane)
            .await,
        ForegroundProcess::Unconfirmed
    ));
    for pane in [terminal(id(23), Some(unseated)), terminal(id(24), None)] {
        assert!(matches!(
            foreground(Ok("codex")).foreground(&pane).await,
            ForegroundProcess::Unconfirmed
        ));
    }
    Ok(())
}

/// The terminals each observer call named, in order.
fn recording_observer() -> (FocusObserver, Arc<StdMutex<Vec<Uuid>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let observer: FocusObserver = Arc::new({
        let seen = Arc::clone(&seen);
        move |terminal| -> BoxFuture<'static, ()> {
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(terminal);
            Box::pin(async {})
        }
    });
    (observer, seen)
}

/// A pool that is never connected: the coordinator only needs one to exist.
fn lazy_pool() -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-slot-route-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

/// Publishes a fresh route into `slot`, as one native runtime start does.
fn publish(
    slot: &TerminalRouteSlot,
) -> Result<(Arc<Coordinator>, Arc<Registry>, Receiver<LifecycleEvent>)> {
    let (registry, events) = Registry::new(16);
    let registry = Arc::new(registry);
    let coordinator = Arc::new(Coordinator::new(
        lazy_pool()?,
        Arc::clone(&registry),
        Runtimes { native: None },
    ));
    let route = Route::new(Arc::clone(&coordinator), TokenSlot::default());
    *slot.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(route));
    Ok((coordinator, registry, events))
}

/// One viewer focuses `terminal` and then unfocuses it.
async fn focus_and_leave(registry: &Registry, terminal: Uuid) -> Result<()> {
    let requester = Requester {
        connection: Uuid::new_v4(),
        caller: Uuid::new_v4(),
    };
    let attachment = registry
        .attach(terminal, requester, Viewer::Web, ViewerBackend::Native)
        .await?;
    registry.set_focus(attachment, requester, true).await?;
    registry.set_focus(attachment, requester, false).await?;
    Ok(())
}

/// The route a wake resolves is the one published now: none before a start, the start's own
/// coordinator and registry after it, and the restart's after a republish. Each published
/// registry tells the observer of focus loss.
#[tokio::test]
async fn the_slot_route_follows_each_published_route() -> Result<()> {
    let slot: TerminalRouteSlot = Arc::new(RwLock::new(None));
    let (observer, calls) = recording_observer();
    let route = SlotRoute::new(Arc::clone(&slot), observer);
    assert!(route.resolve().is_none());

    let (coordinator, registry, _events) = publish(&slot)?;
    let resolved = route.resolve().context("a published route resolves")?;
    assert!(Arc::ptr_eq(&resolved.coordinator, &coordinator));
    assert!(Arc::ptr_eq(&resolved.leases, &registry));
    let first = Uuid::new_v4();
    focus_and_leave(&registry, first).await?;

    let (coordinator, registry, _restarted) = publish(&slot)?;
    let resolved = route.resolve().context("a republished route resolves")?;
    assert!(Arc::ptr_eq(&resolved.coordinator, &coordinator));
    assert!(Arc::ptr_eq(&resolved.leases, &registry));
    let second = Uuid::new_v4();
    focus_and_leave(&registry, second).await?;

    assert_eq!(
        *calls.lock().unwrap_or_else(PoisonError::into_inner),
        [first, second]
    );
    Ok(())
}
