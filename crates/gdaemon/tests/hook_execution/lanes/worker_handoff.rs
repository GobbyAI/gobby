//! Rows for the worker handoff lane; its lane pair adds them.
//!
//! L8b (#26907, D75): the lane's one shared `WorkerHandoff` port, which T17 (tool attribution),
//! A22 (stop) and M8/A27 (compaction) call, hops into Python through the `handoff_delivery`
//! worker op. Every row builds the production port with no override, through
//! `Lanes::build(..).worker_handoff()`, over a pool that never connects and no attached worker,
//! so no row touches the hub. A bound hop then answers `NotServing` at once and logs its one
//! fixed warning; the unbound stub sends nothing and logs nothing. The hop's exact frames are
//! pinned on `OwnedWorkerHandoff` by pair 18 (composer/worker_handoff/tests.rs).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes};
use gobby_daemon::hook_handlers::composer::provider_recovery::{RecoveryJobs, WakeBinding};
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, json};
use uuid::Uuid;

use crate::hook_execution::{HUB, Logs, uuid};

/// The one warning a hop that found no worker logs (composer/worker_handoff.rs:24).
const HOP_FAILED: &str = "Python handoff delivery hop did not complete";

const SESSION: Uuid = Uuid::from_u128(0x26907000_0000_4000_8000_000000000001);
const PROJECT: Uuid = Uuid::from_u128(0x26907000_0000_4000_8000_000000000002);
const EXTERNAL: &str = "l8b-private-external-id";

/// The serve handles over a pool that never connects and a worker slot with nothing attached.
fn handles() -> Result<LaneHandles> {
    let pool = Arc::new(Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-l8b-lane-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let home = std::path::PathBuf::from("/nonexistent/synthetic-l8b-home");
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Ok(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        transcripts: Arc::new(TranscriptHost::new(Arc::clone(&pool), home.clone())),
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&pool),
            || (Utc::now(), Instant::now()),
            |_frame| Box::pin(async {}),
        )),
        pool,
        user_home: home.clone(),
        home,
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        stop: StopControl::new().0,
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
    })
}

/// The admitted binding every hop carries.
fn binding() -> Result<WakeBinding<'static>> {
    Ok(WakeBinding {
        session: SESSION,
        scope: HookMutationScope {
            machine_id: uuid(HUB)?,
            project_id: PROJECT,
        },
        source: "claude",
        external_id: EXTERNAL,
    })
}

/// A successful `set_handoff` completion on AFTER_TOOL (T17).
fn set_handoff_completion() -> HookEvent {
    let mut data = Map::new();
    data.insert("mcp_server".into(), json!("gobby-sessions"));
    data.insert("mcp_tool".into(), json!("set_handoff"));
    data.insert(
        "tool_output".into(),
        json!({"success": true, "result": {"handoff_staged": true, "delivery_pending": true}}),
    );
    HookEvent {
        event_type: HookEventType::AfterTool,
        session_id: EXTERNAL.to_owned(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data,
        machine_id: Some(HUB.to_owned()),
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// The production lanes, built with no override, and a runtime to drive one hop.
fn lane() -> Result<(Lanes, tokio::runtime::Runtime)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok((Lanes::build(handles()?, None), runtime))
}

/// Runs `hop` under a captured log stream and returns its lines.
fn logged(hop: impl FnOnce()) -> Vec<String> {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, hop);
    logs.lines()
}

/// One fixed warning, and no line that names the session or its provider id (8c at the lane).
fn assert_one_hop(lines: &[String], what: &str) {
    let hops = lines
        .iter()
        .filter(|line| line.contains(HOP_FAILED))
        .count();
    assert_eq!(hops, 1, "{what} asks the worker once");
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(EXTERNAL) && !line.contains(&SESSION.to_string())),
        "{what} logs no session identity"
    );
}

/// T17 pin: a `set_handoff` completion hops once.
#[test]
fn an_after_tool_handoff_asks_the_worker_once() -> Result<()> {
    let (lanes, runtime) = lane()?;
    let (binding, event) = (binding()?, set_handoff_completion());
    let lines = logged(|| runtime.block_on(lanes.worker_handoff().after_tool(binding, &event)));
    assert_one_hop(&lines, "the after-tool hop");
    Ok(())
}

/// A22 pin: a STOP hops once.
#[test]
fn a_stop_handoff_asks_the_worker_once() -> Result<()> {
    let (lanes, runtime) = lane()?;
    let binding = binding()?;
    let lines = logged(|| runtime.block_on(lanes.worker_handoff().stop(binding)));
    assert_one_hop(&lines, "the stop hop");
    Ok(())
}

/// M8 pin: a confirmed compact boundary hops once.
#[test]
fn a_compact_boundary_asks_the_worker_once() -> Result<()> {
    let (lanes, runtime) = lane()?;
    let binding = binding()?;
    let lines = logged(|| runtime.block_on(lanes.worker_handoff().compact_boundary(binding)));
    assert_one_hop(&lines, "the boundary hop");
    Ok(())
}

/// A27 pin: a Codex compact watch hops once.
#[test]
fn a_codex_compact_watch_asks_the_worker_once() -> Result<()> {
    let (lanes, runtime) = lane()?;
    let binding = binding()?;
    let lines = logged(|| runtime.block_on(lanes.worker_handoff().codex_compact_watch(binding)));
    assert_one_hop(&lines, "the watch hop");
    Ok(())
}
