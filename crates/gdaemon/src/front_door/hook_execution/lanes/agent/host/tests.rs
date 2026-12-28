//! RED 5135a: the hub agent host's attention self-report and boundary summary. The rows call
//! `HubAgentHost` directly: the attention store keeps its metadata in memory only, so no door row
//! can observe a stored report. Only the row that stores one connects its pool.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::tests::database;
use super::HubAgentHost;
use crate::front_door::hook_execution::lanes::SummaryScheduler;
use crate::front_door::hook_execution::lanes::preparation::tests::unconnected_pool;
use crate::hook_handlers::compaction::CompactionTarget;
use crate::hook_handlers::composer::agent_ports::AgentHostServices;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

const PROJECT: Uuid = Uuid::from_u128(0x5135_a001);
const MACHINE: Uuid = Uuid::from_u128(0x5135_a002);
const WAITER: Uuid = Uuid::from_u128(0x5135_a003);
const OTHER: Uuid = Uuid::from_u128(0x5135_a004);

/// Records every scheduled summary target.
#[derive(Default)]
struct Scheduled(Mutex<Vec<(Uuid, Uuid, Uuid)>>);

impl SummaryScheduler for Scheduled {
    fn schedule(&self, target: CompactionTarget) -> Result<(), HandlerError> {
        self.0.lock().expect("the scheduled list").push((
            target.id,
            target.scope.machine_id,
            target.scope.project_id,
        ));
        Ok(())
    }
}

/// Refuses every summary.
struct Refusing;

impl SummaryScheduler for Refusing {
    fn schedule(&self, _target: CompactionTarget) -> Result<(), HandlerError> {
        Err(HandlerError::SeamUnavailable {
            message: "no scheduler".into(),
        })
    }
}

fn store(pool: Arc<Pool>) -> Arc<AttentionStore> {
    Arc::new(AttentionStore::new(
        pool,
        || (Utc::now(), Instant::now()),
        |_| Box::pin(async {}),
    ))
}

fn waiter() -> WakeBinding<'static> {
    WakeBinding {
        session: WAITER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
        source: "claude",
        external_id: "waiter",
    }
}

/// A waiter's prompt event whose data carries `report` as its attention metadata.
fn reporting(report: Value) -> HookEvent {
    let mut data = Map::new();
    data.insert("attention_metadata".into(), report);
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        source: SessionSource::Claude,
        session_id: "waiter".into(),
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data,
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// Reports `value` for the waiter: whether the host answered Ok, and whether the waiter's entry
/// then holds metadata.
async fn report(host: &HubAgentHost, store: &AttentionStore, value: Value) -> (bool, bool) {
    let answered = host
        .report_attention(waiter(), &reporting(value))
        .await
        .is_ok();
    let stored = store
        .get_metadata(&format!("session:{WAITER}"))
        .await
        .is_some();
    (answered, stored)
}

/// `_agent.py:93-108`: a self-report holds exactly a text and a lifetime. Any other report is
/// ignored, and the hook still answers; the one well-formed report is stored for the reporting
/// session only.
#[tokio::test]
async fn an_attention_self_report_needs_exactly_its_two_keys() -> anyhow::Result<()> {
    let (_database, pool) = database().await?;
    let store = store(pool);
    let host = HubAgentHost::new(Arc::clone(&store), Arc::new(Scheduled::default()));

    let (answered, stored) = report(&host, &store, Value::Null).await;
    assert!(answered, "a null report is answered");
    assert!(!stored, "a null report stores nothing");

    let (answered, stored) = report(&host, &store, json!("waiting")).await;
    assert!(answered, "a string report is answered");
    assert!(!stored, "a string report stores nothing");

    let (answered, stored) = report(&host, &store, json!({"text": "waiting"})).await;
    assert!(answered, "a report without ttl_ms is answered");
    assert!(!stored, "a report without ttl_ms stores nothing");

    let (answered, stored) = report(&host, &store, json!({"ttl_ms": 60_000})).await;
    assert!(answered, "a report without text is answered");
    assert!(!stored, "a report without text stores nothing");

    let extra = json!({"text": "waiting", "ttl_ms": 60_000, "extra": 1});
    let (answered, stored) = report(&host, &store, extra).await;
    assert!(answered, "a report with an extra key is answered");
    assert!(!stored, "a report with an extra key stores nothing");

    let (answered, stored) = report(&host, &store, json!({"text": 7, "ttl_ms": 60_000})).await;
    assert!(answered, "a report whose text is no string is answered");
    assert!(!stored, "a report whose text is no string stores nothing");

    let soon = json!({"text": "waiting", "ttl_ms": "soon"});
    let (answered, stored) = report(&host, &store, soon).await;
    assert!(answered, "a report whose ttl_ms is no number is answered");
    assert!(!stored, "a report whose ttl_ms is no number stores nothing");

    let well_formed = json!({"text": "waiting", "ttl_ms": 60_000});
    let (answered, stored) = report(&host, &store, well_formed).await;
    assert!(answered, "a well-formed report is answered");
    assert!(
        stored,
        "a well-formed report is stored for the reporting session"
    );
    assert!(
        store
            .get_metadata(&format!("session:{OTHER}"))
            .await
            .is_none(),
        "another session's entry stays empty"
    );
    Ok(())
}

/// A store that cannot prove its lease keeps no report, and the hook gets the store's error.
#[tokio::test]
async fn a_self_report_without_a_provable_lease_is_an_error() {
    let store = store(unconnected_pool());
    let host = HubAgentHost::new(Arc::clone(&store), Arc::new(Scheduled::default()));
    let well_formed = json!({"text": "waiting", "ttl_ms": 60_000});
    assert_eq!(report(&host, &store, well_formed).await, (false, false));
}

/// The handler dispatches once for /clear or /exit; the host hands the admitted session on.
#[tokio::test]
async fn a_summary_dispatch_schedules_the_admitted_session_once() {
    let scheduled = Arc::new(Scheduled::default());
    let host = HubAgentHost::new(
        store(unconnected_pool()),
        Arc::clone(&scheduled) as Arc<dyn SummaryScheduler>,
    );

    assert!(host.dispatch_summary(waiter()).await.is_ok());

    assert_eq!(
        *scheduled.0.lock().expect("the scheduled list"),
        [(WAITER, MACHINE, PROJECT)]
    );
}

/// The handler logs a summary that was not scheduled, so the host returns the refusal.
#[tokio::test]
async fn a_refused_summary_dispatch_is_an_error() {
    let host = HubAgentHost::new(store(unconnected_pool()), Arc::new(Refusing));

    assert!(host.dispatch_summary(waiter()).await.is_err());
}
