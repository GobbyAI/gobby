//! R6 and R7: recovery arms the wake host's restart policy only after a safe, complete
//! restart step of the current round, and each new round disarms it first.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use uuid::Uuid;

use super::*;
use crate::wake_host::{Armed, NativeAttentionHost, PolicySnapshot};

/// A context whose extensions hold a wake host over a pool that is never connected.
fn context_with_host() -> (FamilyContext, Arc<NativeAttentionHost>) {
    let pool = Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-restart-policy-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("a lazy pool");
    let mut extensions = Extensions::new();
    extensions.insert(NativeAttentionHost::new(
        Arc::new(pool),
        Uuid::nil(),
        None,
        Arc::new(|_| {}),
    ));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: std::path::PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let host = ctx
        .extension::<NativeAttentionHost>()
        .expect("the context holds the host");
    (ctx, host)
}

/// The compiled order with a native session step that gives `session`, over a context that
/// holds a wake host.
fn policy_fixture(session: Gives) -> (Fixture, Arc<NativeAttentionHost>) {
    policy_driver(
        RECOVERY_ORDER,
        vec![session_step(
            StepTiming::EveryStart,
            probe(RecoverySlot::RestartSessionReconciliation, session),
        )],
    )
}

/// The native session step's registration.
fn session_step(timing: StepTiming, step: Arc<dyn NativeRecoveryStep>) -> Registration {
    (RecoverySlot::RestartSessionReconciliation, timing, step)
}

/// One native registration of the policy fixture.
type Registration = (RecoverySlot, StepTiming, Arc<dyn NativeRecoveryStep>);

/// A recording native step that gives `gives` in `slot`.
fn probe(slot: RecoverySlot, gives: Gives) -> Arc<Probe> {
    Arc::new(Probe {
        slot,
        gives,
        events: Events::default(),
        seen: Mutex::new(Vec::new()),
    })
}

/// A driver over `order` with `registrations`, over a context that holds a wake host.
fn policy_driver(
    order: &'static [SlotSpec],
    registrations: Vec<Registration>,
) -> (Fixture, Arc<NativeAttentionHost>) {
    let (ctx, host) = context_with_host();
    let mut fx = Fixture::new(order, &[], RunMode::Standalone);
    let registry = RecoveryRegistry::default();
    for (slot, timing, step) in registrations {
        registry
            .register(FAMILY, slot, timing, step)
            .expect("each slot takes one registration");
    }
    fx.driver = RecoveryDriver::new(
        order,
        registry.freeze(),
        Vec::new(),
        ctx.clone(),
        fx.progress.clone(),
        RunMode::Standalone,
        BIND_MS,
    );
    fx.driver
        .monitor_readiness
        .set_runner_mode(RunnerMode::Python);
    fx.ctx = ctx;
    (fx, host)
}

/// The compiled order, its session slot left with no Python op.
fn order_without_session_op() -> &'static [SlotSpec] {
    let entries: Vec<SlotSpec> = RECOVERY_ORDER
        .iter()
        .copied()
        .map(|mut entry| {
            if entry.slot == RecoverySlot::RestartSessionReconciliation {
                entry.python_op = None;
            }
            entry
        })
        .collect();
    Box::leak(entries.into_boxed_slice())
}

/// The compiled order without its classification slot, so no carry is ever set.
fn order_without_classification() -> &'static [SlotSpec] {
    let entries: Vec<SlotSpec> = RECOVERY_ORDER
        .iter()
        .copied()
        .filter(|entry| entry.slot != RecoverySlot::HookBarrierClassification)
        .collect();
    Box::leak(entries.into_boxed_slice())
}

/// A native session step that sets the start fence while it runs, then succeeds.
struct Fencing(StopFlag);

impl NativeRecoveryStep for Fencing {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            self.0.set();
            Ok(StepOutput::Done)
        })
    }
}

/// Runs `round` with `classification`, answering every request but the native session step.
async fn run_round(fx: &Fixture, round: Round, classification: Answer, complete: bool) -> i64 {
    let sent = if complete {
        order_without(&[SESSION])
    } else {
        order_without(&[SESSION, WAKE, COMPLETION, CRON])
    };
    run_requests(fx, round, &sent, classification).await
}

/// Runs `round` answering the requests `sent`, with `classification` for the classifier.
async fn run_requests(fx: &Fixture, round: Round, sent: &[&str], classification: Answer) -> i64 {
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        sent,
        [(CLASSIFY, classification), (READY, ready(false))],
    ));
    let _ = fx.run(&mut channel, round, &row).await;
    drained_horizon(&channel)
        .and_then(|horizon| horizon.as_i64())
        .expect("the drain carried the horizon")
}

fn excluded(ids: &[&str]) -> HashSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// R6: a safe, complete restart step arms the policy with its round, horizon and exclusions.
#[tokio::test]
async fn a_safe_restart_step_arms_the_policy() {
    let (fx, host) = policy_fixture(Gives::Done);
    let horizon = run_round(&fx, first_round(), classified(true, true, &["s1"]), true).await;
    assert_eq!(
        host.restart_policy().snapshot().await,
        PolicySnapshot {
            round: 1,
            armed: Some(Armed {
                horizon_ms: horizon,
                excluded: excluded(&["s1"]),
            }),
        }
    );
}

/// R6: an unsafe outcome, an incomplete barrier or a failed step leaves the policy unarmed.
#[tokio::test]
async fn an_unsafe_or_failed_restart_step_leaves_it_unarmed() {
    for (gives, classification, complete, case) in [
        (Gives::Done, classified(true, false, &[]), true, "unsafe"),
        (Gives::Done, lookup_failed(), false, "incomplete"),
        (Gives::Ordinary, clean(), true, "failed"),
    ] {
        let (fx, host) = policy_fixture(gives);
        run_round(&fx, first_round(), classification, complete).await;
        let snapshot = host.restart_policy().snapshot().await;
        assert_eq!(snapshot.armed, None, "{case}");
        assert_eq!(snapshot.round, 1, "{case}: the round still began");
    }
}

/// The first and second queued child of the hold tests.
const CHILDREN: [Uuid; 2] = [Uuid::from_u128(1), Uuid::from_u128(2)];

/// Which of `CHILDREN` the host holds.
fn held(host: &NativeAttentionHost) -> [bool; 2] {
    CHILDREN.map(|child| host.turn_end_idle_held(child))
}

/// A classification that leaves the run of each session in `children` queued.
fn queued(settled: bool, children: &[Uuid]) -> Answer {
    Answer::Result(json!({
        "settled": settled,
        "session_recovery_safe": settled,
        "excluded_session_ids": [],
        "queued_run_ids": children,
        "queued_session_ids": children,
    }))
}

/// D-R3-24, D-R3-27: each complete barrier holds its queued children, whatever the restart
/// step did. An incomplete one changes nothing, so an earlier hold outlasts it.
#[tokio::test]
async fn a_complete_barrier_holds_its_queued_children() {
    let (fx, host) = policy_fixture(Gives::Ordinary);
    run_round(&fx, first_round(), queued(false, &CHILDREN), false).await;
    assert_eq!(held(&host), [false, false], "incomplete");
    run_round(&fx, respawn_round(2), queued(true, &CHILDREN[..1]), true).await;
    assert_eq!(held(&host), [true, false], "complete");
    run_round(&fx, respawn_round(3), queued(false, &CHILDREN[1..]), false).await;
    assert_eq!(held(&host), [true, false], "incomplete after a hold");
    run_round(&fx, respawn_round(4), queued(true, &CHILDREN[1..]), true).await;
    assert_eq!(held(&host), [false, true], "replaced");
    run_round(&fx, respawn_round(5), clean(), true).await;
    assert_eq!(held(&host), [false, false], "nothing queued");
}

/// A native classification that leaves the first child's run queued.
struct QueuedChild {
    settled: bool,
}

impl NativeRecoveryStep for QueuedChild {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            Ok(StepOutput::Outcome(BarrierOutcome {
                settled: self.settled,
                session_recovery_safe: self.settled,
                queued_run_ids: vec![CHILDREN[0].to_string()],
                queued_session_ids: vec![CHILDREN[0].to_string()],
                ..clean_outcome()
            }))
        })
    }
}

fn every_start(slot: RecoverySlot, step: Arc<dyn NativeRecoveryStep>) -> Registration {
    (slot, StepTiming::EveryStart, step)
}

/// D-R3-24: the native round without a worker sets the hold by the same rule.
#[tokio::test]
async fn a_native_round_holds_its_queued_children() {
    for settled in [false, true] {
        let (fx, host) = policy_driver(
            RECOVERY_ORDER,
            vec![
                every_start(
                    RecoverySlot::HookInboxDrain,
                    probe(RecoverySlot::HookInboxDrain, Gives::Drain),
                ),
                every_start(
                    RecoverySlot::HookBarrierClassification,
                    Arc::new(QueuedChild { settled }),
                ),
            ],
        );
        let round = fx
            .driver
            .run_native_round(&FakeRow::default(), 1, None, || true)
            .await
            .expect("the native round executes");
        assert!(round.is_some(), "the native round finishes");
        assert_eq!(held(&host), [settled, false], "settled: {settled}");
    }
}

/// The policy's state after round `round` began and nothing armed it.
fn unarmed(round: u64) -> PolicySnapshot {
    PolicySnapshot { round, armed: None }
}

/// R6: a session slot that neither a native step nor a Python op fills leaves it unarmed.
#[tokio::test]
async fn a_skipped_restart_step_leaves_it_unarmed() {
    let (fx, host) = policy_driver(order_without_session_op(), Vec::new());
    run_round(&fx, first_round(), classified(true, true, &["s1"]), true).await;
    assert_eq!(host.restart_policy().snapshot().await, unarmed(1));
}

/// R6: a once-per-process step that already succeeded is not rerun, and that round's
/// already-done success leaves the policy unarmed.
#[tokio::test]
async fn an_already_done_restart_step_leaves_its_round_unarmed() {
    let step = probe(RecoverySlot::RestartSessionReconciliation, Gives::Done);
    let (fx, host) = policy_driver(
        RECOVERY_ORDER,
        vec![session_step(StepTiming::OncePerProcess, step.clone())],
    );
    let horizon = run_round(&fx, first_round(), classified(true, true, &["s1"]), true).await;
    assert_eq!(
        host.restart_policy()
            .snapshot()
            .await
            .armed
            .map(|armed| armed.horizon_ms),
        Some(horizon),
        "round 1 ran the step and armed"
    );
    run_round(&fx, respawn_round(2), classified(true, true, &["s2"]), true).await;
    assert_eq!(
        lock(&step.seen).len(),
        1,
        "round 2 took the already-done branch"
    );
    assert_eq!(host.restart_policy().snapshot().await, unarmed(2));
}

/// R6: a session step that succeeds after the start fence was set leaves it unarmed.
#[tokio::test]
async fn a_fenced_restart_step_leaves_it_unarmed() {
    let flag = StopFlag::new();
    let (fx, host) = policy_driver(
        RECOVERY_ORDER,
        vec![session_step(
            StepTiming::EveryStart,
            Arc::new(Fencing(flag.clone())),
        )],
    );
    let row = FakeRow::default();
    let mut observed = fx.channel(replies(
        &order_without(&[SESSION]),
        [
            (CLASSIFY, classified(true, true, &["s1"])),
            (READY, ready(false)),
        ],
    ));
    let mut channel = FencedChannel::new(&mut observed, flag.clone());
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
    let result = fx
        .driver
        .run_order(&mut channel, &mut session, first_round(), PHASES_MS, &row)
        .await;
    assert!(flag.is_set(), "the session step ran");
    assert!(result.is_err(), "a fenced order became {result:?}");
    assert_eq!(host.restart_policy().snapshot().await, unarmed(1));
}

/// R6: a session step that runs with no carried classification leaves it unarmed.
#[tokio::test]
async fn a_restart_step_without_a_carry_leaves_it_unarmed() {
    let step = probe(RecoverySlot::RestartSessionReconciliation, Gives::Done);
    let (fx, host) = policy_driver(
        order_without_classification(),
        vec![session_step(StepTiming::EveryStart, step.clone())],
    );
    run_requests(
        &fx,
        first_round(),
        &order_without(&[SESSION, CLASSIFY, WAKE, COMPLETION, CRON]),
        clean(),
    )
    .await;
    assert_eq!(lock(&step.seen).len(), 1, "the session step ran");
    assert_eq!(host.restart_policy().snapshot().await, unarmed(1));
}

/// R7: a late arm from round 1 is refused while round 2 is begun and still unarmed.
#[tokio::test]
async fn a_late_arm_is_refused_while_the_next_round_is_unarmed() {
    let (fx, host) = policy_fixture(Gives::Done);
    let horizon = run_round(&fx, first_round(), classified(true, true, &["s1"]), true).await;
    let policy = host.restart_policy();
    policy.begin_round(2).await;
    assert_eq!(policy.snapshot().await, unarmed(2), "a new round disarms");
    assert!(!policy.arm(1, horizon, excluded(&["s1"])).await, "late arm");
    assert_eq!(policy.snapshot().await, unarmed(2));
}

/// R7: each round disarms before its first step; round 2 holds only its own arm, and a late
/// arm from round 1 is refused whether round 2 armed or not.
#[tokio::test]
async fn a_new_round_replaces_the_previous_arm() {
    let (fx, host) = policy_fixture(Gives::Done);
    run_round(&fx, first_round(), classified(true, true, &["s1"]), true).await;
    let horizon = run_round(&fx, respawn_round(2), classified(true, true, &["s2"]), true).await;
    let policy = host.restart_policy();
    assert_eq!(
        policy.snapshot().await,
        PolicySnapshot {
            round: 2,
            armed: Some(Armed {
                horizon_ms: horizon,
                excluded: excluded(&["s2"]),
            }),
        }
    );
    assert!(!policy.arm(1, horizon, excluded(&["s1"])).await, "late arm");
    assert_eq!(
        policy.snapshot().await.armed.map(|armed| armed.excluded),
        Some(excluded(&["s2"]))
    );

    let (fx, host) = policy_fixture(Gives::Done);
    run_round(&fx, first_round(), classified(true, true, &["s1"]), true).await;
    run_round(&fx, respawn_round(2), classified(true, false, &[]), true).await;
    let policy = host.restart_policy();
    assert_eq!(
        policy.snapshot().await,
        PolicySnapshot {
            round: 2,
            armed: None,
        },
        "an unsafe round 2 leaves round 1's arm behind"
    );
    assert!(
        !policy.arm(1, 0, excluded(&["s1"])).await,
        "late arm after an unsafe round"
    );
    assert_eq!(policy.snapshot().await.armed, None);
}
