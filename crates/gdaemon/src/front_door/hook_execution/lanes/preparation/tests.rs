//! The preparation remainder: the effects the session owner leaves are no-ops, the activation
//! reconcile runs once in the rule pass and not here, and the operator tool classes come from
//! the served tools slot, as the door reads them today.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, FramePublisher, config_channel};
use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::*;
use crate::hook_handlers::composer::provider_recovery::RecoveryJobs;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::caller_sessions::HubCallerSessions;
use crate::mcp::intercept::NativeTools;
use crate::mcp::routing::BackendTable;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

pub(in crate::front_door::hook_execution::lanes) const HUB: Uuid =
    Uuid::from_u128(0x26901000_0000_4000_8000_000000000001);

/// A pool that never connects, for rows that read nothing.
pub(in crate::front_door::hook_execution::lanes) fn unconnected_pool() -> Arc<Pool> {
    let pool = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-l9-lane-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    );
    Arc::new(pool.expect("a pool that never connects"))
}

/// The lanes' shared handles over `pool` and `publisher`, as serve's `lane_handles` builds them.
pub(crate) fn handles(pool: Arc<Pool>, publisher: Arc<dyn FramePublisher>) -> LaneHandles {
    let home = PathBuf::from("/nonexistent/synthetic-l9-home");
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        transcripts: Arc::new(TranscriptHost::new(Arc::clone(&pool), home.clone())),
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&pool),
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        )),
        pool,
        user_home: home.clone(),
        home,
        hub: HUB,
        config,
        publisher,
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
    }
}

pub(in crate::front_door::hook_execution::lanes) fn broker() -> Arc<dyn FramePublisher> {
    Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()))
}

pub(in crate::front_door::hook_execution::lanes) fn event(kind: HookEventType) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: "l9-external".to_owned(),
        source: SessionSource::Codex,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: Some(HUB.to_string()),
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// One server with an operator tool and an ordinary tool.
struct OperatorFamily;

impl ToolFamily for OperatorFamily {
    fn server(&self) -> ToolServer {
        let tool = |name| {
            ToolDefinition::new(name, "fixture tool", |_, _: Value| async {
                Ok(Value::Null)
            })
        };
        ToolServer::new(
            "l9-fixture",
            "Operator classification fixture",
            vec![
                tool("drive_fixture_pane").terminal_control(true),
                tool("read_fixture_note"),
            ],
        )
    }
}

fn served_tools(pool: &Arc<Pool>) -> Arc<NativeTools> {
    let registry = ToolRegistry::new(vec![Box::new(OperatorFamily)]).expect("fixture registry");
    let entries: Vec<_> = BackendTable::compiled_default(&registry)
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let table = BackendTable::new(entries, None).expect("the default table builds");
    Arc::new(NativeTools::new(
        registry,
        table,
        Arc::new(HubCallerSessions::new(Arc::clone(pool))),
    ))
}

#[tokio::test]
async fn the_remainder_reads_operator_tools_from_the_served_slot() {
    let pool = unconnected_pool();
    let handles = handles(Arc::clone(&pool), broker());
    let tools = served_tools(&pool);
    handles.tools.fill(&tools);
    let lane = bind(&handles);

    let policy = lane
        .tool_classes(&event(HookEventType::BeforeTool))
        .await
        .expect("the remainder answers tool classes");

    assert!(policy.is_operator_tool(Some("drive_fixture_pane")));
    assert!(!policy.is_operator_tool(Some("read_fixture_note")));
    assert_eq!(
        policy,
        handles.tools.tool_class_policy(),
        "the door's own source"
    );
}

#[tokio::test]
async fn before_the_fill_no_tool_is_an_operator_tool() {
    let lane = bind(&handles(unconnected_pool(), broker()));

    let policy = lane
        .tool_classes(&event(HookEventType::BeforeTool))
        .await
        .expect("the remainder answers tool classes");

    assert_eq!(
        policy,
        ToolClassPolicy::default(),
        "an empty slot names no operator tool, as the door reads it"
    );
}

#[tokio::test]
async fn the_remainder_reconcile_leaves_activation_to_the_rule_pass() {
    let lane = bind(&handles(unconnected_pool(), broker()));
    for kind in [
        HookEventType::SessionStart,
        HookEventType::BeforeAgent,
        HookEventType::BeforeTool,
    ] {
        let mut hook = event(kind);
        let before = hook.clone();

        lane.reconcile(&mut hook).await.expect("reconcile answers");

        assert_eq!(hook, before);
    }
}

#[tokio::test]
async fn every_effect_the_session_owner_leaves_is_a_no_op() {
    let lane = bind(&handles(unconnected_pool(), broker()));
    for (kind, effect) in [
        (
            HookEventType::BeforeTool,
            PreparationEffect::RepairCodexSeat,
        ),
        (HookEventType::AfterTool, PreparationEffect::SettleReceipts),
        (HookEventType::BeforeTool, PreparationEffect::SettleReceipts),
        (HookEventType::BeforeAgent, PreparationEffect::ActivityPulse),
        (
            HookEventType::AfterTool,
            PreparationEffect::ReconcileNativeBindings,
        ),
        (
            HookEventType::BeforeAgent,
            PreparationEffect::MachineIngress,
        ),
        (HookEventType::Stop, PreparationEffect::RecheckTranscript),
    ] {
        let mut hook = event(kind);
        for scope in [EpochScope::Local, EpochScope::Remote(HUB)] {
            let answer = lane.effect(&mut hook, scope, None, effect).await;
            assert!(
                matches!(answer, Ok(None)),
                "{effect:?} on {kind:?} in {scope:?}: {answer:?}"
            );
        }
    }
}
