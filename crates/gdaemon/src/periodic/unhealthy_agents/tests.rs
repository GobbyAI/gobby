//! RED 5139 item 4: the sweep's step, its construction from the lease, and the remote
//! reconcile op it calls after each pass (#26965 A1). No row touches a database: the pool is
//! built without connecting, and each pass is a scripted future.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::capture::RunTerminal;
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::spawn_occupancy::{SpawnClaim, SpawnOccupancy, SpawnResource};
use gobby_agents::unhealthy::{DeadTerminal, SweepPass, UnhealthyPorts};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::{SpawnOwners, Uncertain};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    PASS_FAILED, RECONCILE_OP, SweepHost, held_terminals, monitor_pass, step, sweep_owners,
};
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{
    Answer, FakeWorker, Loss, Rig, call_around_loss, leased_pool, rig,
};
use crate::periodic::natives::NativeContext;
use crate::run_cleanup::RunCleanup;
use crate::workspace_effects::owners::CoexistingOwners;

const RUN: Uuid = Uuid::from_u128(0x5139_0001);
const OTHER_RUN: Uuid = Uuid::from_u128(0x5139_0002);
const MACHINE: &str = "51390000-0000-4000-8000-000000000003";
const DEPLOYMENT: &str = "unhealthy-sweep-step-fixture";

/// Ports a construction row never sweeps with.
struct UnusedPorts;

impl UnhealthyPorts for UnusedPorts {
    fn terminal(&self, _run_id: Uuid, _terminal_id: Uuid) -> Box<dyn RunTerminal + '_> {
        unreachable!("a construction row never sweeps")
    }

    fn dead_terminal(
        &self,
        _run_id: Uuid,
        _unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        unreachable!("a construction row never sweeps")
    }
}

pub(crate) fn sweep_host() -> SweepHost {
    SweepHost {
        ports: Arc::new(UnusedPorts),
        sessions: Arc::new(|_| {}),
    }
}

/// A delivery a construction row never hands a run to.
struct UnusedDelivery;

impl CompletionDelivery for UnusedDelivery {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        unreachable!("a construction row never sweeps")
    }
}

pub(crate) fn run_cleanup(
    pool: &Arc<Pool>,
    home: &Path,
    delivery: Arc<dyn CompletionDelivery>,
) -> RunCleanup {
    let attention = AttentionStore::new(
        Arc::clone(pool),
        || (Utc::now(), Instant::now()),
        |_| Box::pin(async {}),
    );
    RunCleanup::new(
        Arc::clone(pool),
        Arc::new(attention),
        delivery,
        home.to_owned(),
        // Ahead, so a runner the test starts counts as an earlier daemon's.
        std::time::SystemTime::now() + std::time::Duration::from_secs(60 * 60),
    )
}

/// What a lease gives the step's constructor. Each flag leaves one input out.
#[derive(Clone, Copy)]
pub(crate) struct Inputs {
    pub(crate) fence: bool,
    pub(crate) armed: bool,
    pub(crate) family: bool,
    pub(crate) host: bool,
    pub(crate) cleanup: bool,
    pub(crate) machine_id: bool,
    pub(crate) worker_ops: bool,
}

impl Inputs {
    pub(crate) const ALL: Self = Self {
        fence: true,
        armed: true,
        family: true,
        host: true,
        cleanup: true,
        machine_id: true,
        worker_ops: true,
    };
}

/// A lease's inputs for the step: a home, a pool built without connecting, the fence the pool
/// is armed with, and a family context over that pool.
pub(crate) struct SweepLease {
    home: TempDir,
    fence: WriteFence,
    family: FamilyContext,
    inputs: Inputs,
}

impl SweepLease {
    pub(crate) fn new(inputs: Inputs) -> Self {
        let home = tempfile::tempdir().expect("a temporary home");
        if inputs.machine_id {
            std::fs::write(home.path().join("machine_id"), MACHINE).expect("the machine id");
        }
        let pool = Arc::new(
            Pool::build(
                "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-unhealthy-step-test".into(),
                    acquire_timeout: Duration::from_secs(1),
                },
            )
            .expect("the pool builds without connecting"),
        );
        let fence = WriteFence::new(DEPLOYMENT, 1);
        pool.rebind_fence(if inputs.armed {
            fence.clone()
        } else {
            WriteFence::new(DEPLOYMENT, 2)
        });
        let mut extensions = Extensions::new();
        if inputs.host {
            extensions.insert(sweep_host());
        }
        if inputs.cleanup {
            extensions.insert(run_cleanup(&pool, home.path(), Arc::new(UnusedDelivery)));
        }
        if inputs.worker_ops {
            extensions.insert(WorkerOps::<WorkerLink>::new(watch::channel(None).1));
        }
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let unbound = FamilyContext::unconfigured();
        let family = FamilyContext::new(ContextParts {
            publisher: unbound.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Self {
            home,
            fence,
            family,
            inputs,
        }
    }

    pub(crate) fn context(&self) -> NativeContext<'_> {
        NativeContext {
            database_url: "postgresql://unused",
            home: self.home.path(),
            fence: self.inputs.fence.then_some(&self.fence),
            family: self.inputs.family.then_some(&self.family),
            native_families: None,
            clock: None,
        }
    }
}

#[test]
fn the_step_builds_from_a_fenced_lease_with_the_sweep_host() {
    for worker_ops in [true, false] {
        let lease = SweepLease::new(Inputs {
            worker_ops,
            ..Inputs::ALL
        });

        assert!(
            step(&lease.context()).is_ok(),
            "the step builds (worker ops: {worker_ops})"
        );
    }
}

#[test]
fn the_step_refuses_a_lease_missing_any_other_input() {
    let cases = [
        (
            "no fence",
            Inputs {
                fence: false,
                ..Inputs::ALL
            },
        ),
        (
            "a pool armed with another fence",
            Inputs {
                armed: false,
                ..Inputs::ALL
            },
        ),
        (
            "no family context",
            Inputs {
                family: false,
                ..Inputs::ALL
            },
        ),
        (
            "no sweep host",
            Inputs {
                host: false,
                ..Inputs::ALL
            },
        ),
        (
            "no run cleanup",
            Inputs {
                cleanup: false,
                ..Inputs::ALL
            },
        ),
        (
            "no machine id",
            Inputs {
                machine_id: false,
                ..Inputs::ALL
            },
        ),
    ];
    for (case, inputs) in cases {
        let lease = SweepLease::new(inputs);

        assert!(step(&lease.context()).is_err(), "{case}: the step refuses");
    }
}

fn attached(rig: &Rig) -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(Some(rig.ops.clone())).1)
}

fn detached() -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(None).1)
}

fn ended(runs: &[Uuid]) -> SweepPass {
    SweepPass {
        ended: runs.to_vec(),
        ..SweepPass::default()
    }
}

fn reconcile_frame() -> (String, Value) {
    (RECONCILE_OP.to_owned(), json!({}))
}

#[tokio::test(start_paused = true)]
async fn a_pass_calls_the_reconcile_op_once_after_the_sweep_and_counts_both() {
    let worker = rig([Answer::Reply(json!({"available": true, "cleaned": 2}))]);
    let frames_at_pass_end = Arc::new(AtomicBool::new(true));
    let recorder = Arc::clone(&frames_at_pass_end);
    let seen = worker.worker.clone();
    let pass = async move {
        recorder.store(seen.frames().is_empty(), Ordering::SeqCst);
        Ok(ended(&[RUN]))
    };

    let outcome = monitor_pass(pass, &leased_pool().0, Some(&attached(&worker))).await;

    assert!(
        frames_at_pass_end.load(Ordering::SeqCst),
        "no op is called before the pass ends"
    );
    assert_eq!(worker.worker.frames(), vec![reconcile_frame()]);
    assert_eq!(
        (outcome.ok, outcome.error, outcome.count),
        (true, None, Some(3))
    );
}

#[tokio::test(start_paused = true)]
async fn a_pass_that_cannot_read_its_runs_fails_with_a_fixed_text_and_calls_no_op() {
    let worker = rig([]);
    let pass = async { Err(RunReadError::Decode { column: "status" }) };

    let outcome = monitor_pass(pass, &leased_pool().0, Some(&attached(&worker))).await;

    assert!(worker.worker.frames().is_empty(), "no op is called");
    assert_eq!(
        (outcome.ok, outcome.error.as_deref(), outcome.count),
        (false, Some(PASS_FAILED), None)
    );
}

#[tokio::test(start_paused = true)]
async fn an_op_that_fails_or_finds_nothing_leaves_the_pass_result_standing() {
    let cases = [
        (
            "op failed",
            Answer::Error("op_failed", "synthetic worker message"),
        ),
        (
            "unknown op",
            Answer::Error("unknown_command", "synthetic worker message"),
        ),
        ("lost reply", Answer::Lost),
        ("malformed reply", Answer::Malformed),
        ("unanswered", Answer::Wedged),
        ("no reconciler", Answer::Reply(json!({"available": false}))),
        (
            "reply of another shape",
            Answer::Reply(json!({"cleaned": "two"})),
        ),
    ];
    for (case, answer) in cases {
        let worker = rig([answer]);

        let outcome = monitor_pass(
            async { Ok(ended(&[RUN])) },
            &leased_pool().0,
            Some(&attached(&worker)),
        )
        .await;

        assert_eq!(worker.worker.frames(), vec![reconcile_frame()], "{case}");
        assert_eq!(
            (outcome.ok, outcome.error, outcome.count),
            (true, None, Some(1)),
            "{case}: the pass's own result stands"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn without_worker_ops_the_pass_still_runs_and_stands() {
    let ran = Arc::new(AtomicBool::new(false));

    let recorder = Arc::clone(&ran);
    let pass = async move {
        recorder.store(true, Ordering::SeqCst);
        Ok(ended(&[RUN, OTHER_RUN]))
    };
    let outcome = monitor_pass::<FakeWorker>(pass, &leased_pool().0, None).await;

    assert!(ran.load(Ordering::SeqCst), "the pass runs");
    assert_eq!(
        (outcome.ok, outcome.error, outcome.count),
        (true, None, Some(2))
    );

    let outcome = monitor_pass(
        async { Ok(ended(&[RUN])) },
        &leased_pool().0,
        Some(&detached()),
    )
    .await;

    assert_eq!(
        (outcome.ok, outcome.error, outcome.count),
        (true, None, Some(1)),
        "worker ops with no generation attached"
    );
}

#[tokio::test(start_paused = true)]
async fn runs_whose_check_failed_leave_the_step_ok_and_the_reconcile_still_runs() {
    let worker = rig([Answer::Reply(json!({"available": true, "cleaned": 0}))]);
    let pass = async {
        Ok(SweepPass {
            ended: Vec::new(),
            unanswered: vec![OTHER_RUN],
            failed: vec![(RUN, "stop")],
            ..SweepPass::default()
        })
    };

    let outcome = monitor_pass(pass, &leased_pool().0, Some(&attached(&worker))).await;

    assert_eq!(worker.worker.frames(), vec![reconcile_frame()]);
    assert_eq!(
        (outcome.ok, outcome.error, outcome.count),
        (true, None, Some(0))
    );
}

/// A pass whose own write was refused for a lost lease must not go on to the worker op, which
/// ends runs of its own (#27285).
#[tokio::test(start_paused = true)]
async fn a_pass_refused_for_a_lost_lease_fails_and_calls_no_op() {
    let worker = rig([Answer::Reply(json!({"available": true, "cleaned": 1}))]);
    let pool = SweepLease::new(Inputs::ALL)
        .family
        .serve_pool()
        .expect("the serve pool");
    pool.revoke_fence();
    let capture = pool.capture_fence();
    let pass = async {
        pool.transaction(None, async |_| Ok::<_, TransactionError>(()))
            .await
            .expect_err("a revoked pool refuses the write");
        Ok(SweepPass {
            failed: vec![(RUN, "stop")],
            ..SweepPass::default()
        })
    };

    let outcome = capture
        .scope(monitor_pass(
            pass,
            &leased_pool().0,
            Some(&attached(&worker)),
        ))
        .await;

    assert_eq!(worker.worker.frames(), Vec::new(), "no op is called");
    assert_eq!((outcome.ok, outcome.count), (false, None));
    let error = outcome.error.expect("the lost lease is reported");
    assert!(error.contains("stale deployment authority"), "{error}");
}

/// The lease can also be lost after the pass's own check, while the op waits for the worker.
#[tokio::test(start_paused = true)]
async fn remote_runs_are_not_reconciled_after_the_lease_is_lost() {
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([
            Answer::Held(Value::Null),
            Answer::Reply(json!({"available": true, "cleaned": 2})),
        ]);
        let (pool, fence) = leased_pool();
        let ops = attached(&rig);

        let call = monitor_pass(async { Ok(ended(&[RUN])) }, &pool, Some(&ops));
        let (outcome, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

        if loss.is_none() {
            assert_eq!(sent, [RECONCILE_OP]);
            assert_eq!(outcome.count, Some(3));
        } else {
            assert_eq!(sent, Vec::<String>::new(), "{loss:?}");
            assert_eq!(
                outcome.count,
                Some(1),
                "{loss:?}: the pass's own result stands"
            );
        }
    }
}

const TERMINAL: Uuid = Uuid::from_u128(0x5139_00a1);
const OTHER_TERMINAL: Uuid = Uuid::from_u128(0x5139_00a2);
const OUTSIDER: Uuid = Uuid::from_u128(0x5139_00af);
const ASKED: [Uuid; 2] = [TERMINAL, OTHER_TERMINAL];

/// The worker's half of the coexisting owner set: one scripted answer (`None` is uncertain),
/// recording each set of terminals it is asked about.
struct WorkerHalf {
    answer: Option<Vec<Uuid>>,
    asked: Mutex<Vec<Vec<Uuid>>>,
}

impl WorkerHalf {
    fn answering(answer: Option<Vec<Uuid>>) -> Self {
        Self {
            answer,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<Vec<Uuid>> {
        self.asked.lock().expect("the asked list").clone()
    }
}

impl SpawnOwners for &WorkerHalf {
    async fn workspace_spawns_in_flight(&self, _pane_ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        unreachable!("the sweep asks only about terminals")
    }

    async fn terminal_spawns_in_doubt(
        &self,
        terminal_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, Uncertain> {
        self.asked
            .lock()
            .expect("the asked list")
            .push(terminal_ids.to_vec());
        self.answer.clone().ok_or(Uncertain)
    }
}

/// Native spawn occupancy, initialized with the terminals it holds, or uninitialized.
fn occupancy(held: Option<&[Uuid]>) -> Arc<SpawnOccupancy> {
    let native = Arc::new(SpawnOccupancy::default());
    if let Some(held) = held {
        let claims: Vec<_> = held
            .iter()
            .map(|terminal| SpawnClaim {
                resource: SpawnResource::Terminal(*terminal),
                attempt_id: Uuid::from_u128(0x5139_00c1),
            })
            .collect();
        native
            .initialize(&claims)
            .expect("the occupancy initializes");
    }
    native
}

fn sorted(mut terminals: Vec<Uuid>) -> Vec<Uuid> {
    terminals.sort_unstable();
    terminals
}

/// H2: with no owner set, every terminal of the pass is held.
#[tokio::test]
async fn with_no_owners_every_terminal_of_the_pass_is_held() {
    let held = held_terminals::<CoexistingOwners<&WorkerHalf>>(None, &ASKED).await;

    assert_eq!(sorted(held), sorted(ASKED.to_vec()));
}

/// One unavailable-answer case: its name, the worker's answer (`None` is uncertain) and the
/// native occupancy (`None` is uninitialized).
type UnavailableCase = (&'static str, Option<Vec<Uuid>>, Option<&'static [Uuid]>);

/// H2 and H3: an uncertain or out-of-set answer holds every terminal, never part of them, and
/// the owner set is asked once, about exactly the pass's terminals.
#[tokio::test]
async fn an_unavailable_answer_holds_every_terminal_of_the_pass() {
    let cases: [UnavailableCase; 4] = [
        ("worker uncertain", None, Some(&[])),
        (
            "worker names a terminal outside the pass",
            Some(vec![OUTSIDER]),
            Some(&[]),
        ),
        (
            "worker names one asked terminal and an outsider",
            Some(vec![TERMINAL, OUTSIDER]),
            Some(&[]),
        ),
        ("native occupancy uninitialized", Some(Vec::new()), None),
    ];
    for (case, answer, native) in cases {
        let worker = WorkerHalf::answering(answer);
        let owners = CoexistingOwners {
            python: &worker,
            native: occupancy(native),
        };

        let held = held_terminals(Some(&owners), &ASKED).await;

        assert_eq!(
            sorted(held),
            sorted(ASKED.to_vec()),
            "{case}: every terminal is held"
        );
        assert_eq!(
            worker.asked(),
            vec![ASKED.to_vec()],
            "{case}: asked once, exactly"
        );
    }
}

/// H4 (ii): native occupancy holds a terminal while the worker's answer is empty, so that run's
/// terminal is held; with neither holding it, nothing is held.
#[tokio::test]
async fn native_occupancy_holds_a_terminal_the_worker_does_not() {
    let cases: [(&str, &[Uuid], Vec<Uuid>); 2] = [
        ("native holds one", &[TERMINAL], vec![TERMINAL]),
        ("neither holds any", &[], Vec::new()),
    ];
    for (case, native, expected) in cases {
        let worker = WorkerHalf::answering(Some(Vec::new()));
        let owners = CoexistingOwners {
            python: &worker,
            native: occupancy(Some(native)),
        };

        let held = held_terminals(Some(&owners), &ASKED).await;

        assert_eq!(sorted(held), expected, "{case}");
        assert_eq!(
            worker.asked(),
            vec![ASKED.to_vec()],
            "{case}: asked once, exactly"
        );
    }
}

/// One owner-set case: its name, the worker's answer (`None`: no worker ops), the native
/// occupancy (`None`: absent; `Some(None)`: present but uninitialized) and the held terminals.
type OwnerCase = (
    &'static str,
    Option<Vec<Uuid>>,
    Option<Option<&'static [Uuid]>>,
    Vec<Uuid>,
);

/// O1 and O3: with the occupancy absent no native spawn exists, so the worker's answer alone
/// decides; an occupancy present but not ready holds every terminal, and so does a sweep
/// without worker ops.
#[tokio::test]
async fn the_owner_set_falls_back_to_the_worker_only_while_the_occupancy_is_absent() {
    let cases: [OwnerCase; 4] = [
        (
            "occupancy absent",
            Some(vec![TERMINAL]),
            None,
            vec![TERMINAL],
        ),
        (
            "occupancy present but uninitialized",
            Some(vec![TERMINAL]),
            Some(None),
            ASKED.to_vec(),
        ),
        (
            "occupancy present and ready",
            Some(vec![TERMINAL]),
            Some(Some(&[OTHER_TERMINAL])),
            ASKED.to_vec(),
        ),
        ("no worker ops", None, Some(Some(&[])), ASKED.to_vec()),
    ];
    for (case, answer, native, expected) in cases {
        let worker = answer
            .clone()
            .map(|answer| WorkerHalf::answering(Some(answer)));
        let owners = sweep_owners(worker.as_ref(), native.map(occupancy));
        assert_eq!(owners.is_some(), worker.is_some(), "{case}: an owner set");

        let held = held_terminals(owners.as_ref(), &ASKED).await;

        assert_eq!(sorted(held), sorted(expected), "{case}");
        let asked = worker.as_ref().map(WorkerHalf::asked);
        assert_eq!(
            asked,
            answer.map(|_| vec![ASKED.to_vec()]),
            "{case}: the worker is asked once, exactly"
        );
    }
}
