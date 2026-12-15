use std::sync::Mutex;

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::*;
use crate::lifecycle::worker_exchange::ExchangeDriver;
use crate::lifecycle::worker_handshake::{ChannelError, WorkerSession};
use crate::periodic::{AdmissionDeps, admission::admit_generation, steps};

const FENCED: &str = "recovery.fenced_run_ids";
const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";
const RECONCILE: &str = "recovery.agent_run_reconciliation";

struct Peer {
    sent: Arc<Mutex<Vec<Value>>>,
    classifications: usize,
    fail_fenced: bool,
}

impl WorkerChannel for Peer {
    async fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        let wire: Value = serde_json::from_slice(request).unwrap();
        if self.fail_fenced && wire["body"]["op"] == FENCED {
            let reply = json!({
                "protocol_version": 1,
                "generation": wire["generation"],
                "operation_id": wire["operation_id"],
                "error": {"code": "op_failed", "message": "fence read failed"},
            });
            self.sent.lock().unwrap().push(wire);
            return Ok(serde_json::to_vec(&reply).unwrap());
        }
        let payload = match wire["body"]["op"].as_str().unwrap() {
            FENCED => json!(["run-1"]),
            DRAIN => json!({
                "_type": "HookInboxBarrierResult",
                "replayed": 1,
                "timed_out": false,
                "unresolved_run_ids": [],
                "unresolved_session_ids": ["session-1"],
                "residue_hook_count": 0,
                "live_hook_count": 0,
                "receipt_count": 1,
            }),
            CLASSIFY => {
                self.classifications += 1;
                json!({
                    "settled": self.classifications == 2,
                    "session_recovery_safe": self.classifications == 1,
                    "excluded_session_ids": ["session-1"],
                    "queued_run_ids": [],
                    "queued_session_ids": [],
                })
            }
            RECONCILE => json!(1),
            "periodic.schedule" => json!({
                "groups": [{
                    "group": "probe-monitor",
                    "first_run_ms": 5_000,
                    "segments": [{"segment": 0, "kind": "python"}],
                }],
            }),
            op => panic!("unexpected worker operation {op}"),
        };
        let reply = json!({
            "protocol_version": 1,
            "generation": wire["generation"],
            "operation_id": wire["operation_id"],
            "result": payload,
        });
        self.sent.lock().unwrap().push(wire);
        Ok(serde_json::to_vec(&reply).unwrap())
    }
}

#[tokio::test]
async fn a_lend_reclassifies_only_on_its_own_settled_result() {
    let (retire, mut retirements) = mpsc::unbounded_channel();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (driver, client) = ExchangeDriver::spawn(
        Peer {
            sent: Arc::clone(&sent),
            classifications: 0,
            fail_fenced: false,
        },
        WorkerSession::new(5).unwrap(),
        retire,
    );
    let recovery = Arc::new(RecoveryDriver::new(
        &[],
        Vec::new(),
        Vec::new(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Node,
        1_500,
    ));
    let registry = Registry::new(steps::groups());
    bind(&registry, &recovery).unwrap();
    let native = registry.native(STEP).unwrap();
    let (_stop, stop) = watch::channel(false);
    for _ in 0..2 {
        let outcome = native
            .run(NativeStop(stop.clone()), None, Some(&client))
            .await;
        assert!(outcome.ok, "{outcome:?}");
    }
    assert!(recovery.held().is_empty());
    assert!(retirements.try_recv().is_err());
    {
        let sent = sent.lock().unwrap();
        let ops: Vec<_> = sent
            .iter()
            .map(|wire| wire["body"]["op"].as_str().unwrap())
            .collect();
        assert_eq!(
            ops,
            [FENCED, DRAIN, CLASSIFY, FENCED, DRAIN, CLASSIFY, RECONCILE]
        );
        assert_eq!(sent[1]["body"]["params"]["restart_horizon_ms"], 1_500);
        assert_eq!(
            sent[6]["body"]["params"],
            json!({"run_ids": ["run-1"], "excluded_run_ids": []})
        );
    }
    let mut spec = steps::groups()
        .into_iter()
        .find(|group| group.slots.contains(&RecoverySlot::AgentLifecycleMonitor))
        .unwrap();
    spec.group = "probe-monitor".to_owned();
    let registry = Registry::new(vec![spec]);
    registry.set_generation(Some(5));
    let admission = admit_generation(
        5,
        &client,
        &Default::default(),
        &registry,
        AdmissionDeps { hub: false },
        None,
    )
    .await
    .unwrap();
    assert!(admission.groups.is_empty());
    assert_eq!(
        registry
            .statuses()
            .group("probe-monitor")
            .unwrap()
            .withheld
            .as_deref(),
        Some("withheld:AgentLifecycleMonitor")
    );
    driver.drain().await;
}

#[tokio::test]
async fn a_failed_lend_reports_one_failed_outcome_and_sends_no_further_recovery_op() {
    let (retire, _retirements) = mpsc::unbounded_channel();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (driver, client) = ExchangeDriver::spawn(
        Peer {
            sent: Arc::clone(&sent),
            classifications: 0,
            fail_fenced: true,
        },
        WorkerSession::new(5).unwrap(),
        retire,
    );
    let recovery = Arc::new(RecoveryDriver::new(
        &[],
        Vec::new(),
        Vec::new(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Node,
        1_500,
    ));
    let registry = Registry::new(steps::groups());
    bind(&registry, &recovery).unwrap();
    let native = registry.native(STEP).unwrap();
    let (_stop, stop) = watch::channel(false);
    let outcome = native.run(NativeStop(stop), None, Some(&client)).await;
    assert!(!outcome.ok, "{outcome:?}");
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("scoped reclassification failed")),
        "{outcome:?}"
    );
    let ops: Vec<String> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|wire| wire["body"]["op"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ops,
        [FENCED],
        "the failed lend is neither retried nor continued"
    );
    assert!(recovery.held().is_empty());
    driver.drain().await;
}
