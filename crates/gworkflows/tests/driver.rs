#[path = "support/driver_cases.rs"]
pub mod driver_cases;

use driver_cases::*;
use gobby_core::route_family::BoxFut;
use gobby_workflows::{
    definitions::RuleTriggerEvent,
    engine::{
        driver::{DriverError, RuleAuditRecord, RuleDriver},
        tool_class::ToolClassPolicy,
    },
    event::{HookEventType, SessionSource},
};
use serde_json::{Map, Value, json};
use std::{
    future::{Future, ready},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[tokio::test]
async fn same_session_serializes_while_distinct_session_proceeds() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut first = event(SessionSource::Codex);
    first.data.insert("fixture_pause".into(), json!(true));
    let mut second = event(SessionSource::Codex);
    let mut other = event(SessionSource::Codex);
    let session = Uuid::from_u128(101);
    let (mut a, mut b, mut c) = (Admission(0), Admission(0), Admission(0));
    let mut cx = Context::from_waker(Waker::noop());
    let mut held = pin!(driver.evaluate(input(&mut first, Some(session), &classes, &mut a)));
    assert!(matches!(held.as_mut().poll(&mut cx), Poll::Pending));
    let mut queued = pin!(driver.evaluate(input(&mut second, Some(session), &classes, &mut b)));
    assert!(matches!(queued.as_mut().poll(&mut cx), Poll::Pending));
    assert!(
        driver
            .evaluate(input(
                &mut other,
                Some(Uuid::from_u128(102)),
                &classes,
                &mut c
            ))
            .await
            .is_ok()
    );
    assert_eq!(probe.trace().len(), 2);
}

#[tokio::test]
async fn deadline_releases_admission_without_persisting() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut paused = event(SessionSource::Codex);
    paused.data.insert("fixture_pause".into(), json!(true));
    let mut admission = Admission(0);
    let mut request = input(
        &mut paused,
        Some(Uuid::from_u128(103)),
        &classes,
        &mut admission,
    );
    request.deadline = Instant::now() + Duration::from_millis(20);
    let result = tokio::time::timeout(Duration::from_secs(1), driver.evaluate(request)).await;
    assert!(matches!(result, Ok(Err(DriverError::DeadlineExceeded))));
    assert_eq!(admission.0, 1);
    assert!(probe.variables().is_empty());
    assert_eq!(probe.loads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dropped_observation_releases_admission_without_changes() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut paused = event(SessionSource::Codex);
    paused.data.insert("fixture_pause".into(), json!(true));
    let session = Uuid::from_u128(104);
    let mut admission = Admission(0);
    {
        let mut future =
            pin!(driver.evaluate(input(&mut paused, Some(session), &classes, &mut admission)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    }
    assert_eq!(admission.0, 1);
    assert!(probe.variables().is_empty());
    let mut next = event(SessionSource::Codex);
    assert!(
        driver
            .evaluate(input(&mut next, Some(session), &classes, &mut admission))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn every_provider_supplies_its_read_only_capability_fact() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let cases = [
        (SessionSource::Agy, false),
        (SessionSource::Claude, true),
        (SessionSource::Droid, false),
        (SessionSource::Git, false),
        (SessionSource::Grok, false),
        (SessionSource::Codex, false),
        (SessionSource::Pipeline, false),
        (SessionSource::Unknown, false),
    ];
    for (index, (source, expected)) in cases.into_iter().enumerate() {
        let mut hook = event(source);
        let mut admission = Admission(0);
        assert!(
            driver
                .evaluate(input(
                    &mut hook,
                    Some(Uuid::from_u128(105)),
                    &classes,
                    &mut admission
                ))
                .await
                .is_ok()
        );
        assert_eq!(probe.trace()[index].can_rewrite_input, expected);
    }
}

#[tokio::test]
async fn invalid_trigger_cardinality_does_not_evaluate() {
    for triggers in [
        vec![],
        vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::TurnEnd],
    ] {
        let probe = Arc::new(Probe::default());
        let mut lifecycle = ObserveNote::standard(probe.clone());
        lifecycle.triggers = triggers;
        let driver = subject(vec![note_row()], probe.clone(), Arc::new(lifecycle));
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        assert!(matches!(
            driver
                .evaluate(input(
                    &mut hook,
                    Some(Uuid::from_u128(106)),
                    &classes,
                    &mut admission
                ))
                .await,
            Err(DriverError::InputUnavailable)
        ));
        assert_eq!(probe.loads.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn separate_fact_is_visible_to_condition_without_persistence() {
    let probe = Arc::new(Probe::default());
    let mut lifecycle = ObserveNote::standard(probe.clone());
    lifecycle
        .facts
        .insert("fixture_label".into(), json!("sample"));
    let driver = subject(vec![fact_row()], probe.clone(), Arc::new(lifecycle));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(107)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture pass");
    assert_eq!(
        result.eager_changes.get("fixture_fact_seen"),
        Some(&json!(true))
    );
    assert!(!result.eager_changes.contains_key("fixture_label"));
    assert!(!probe.variables().contains_key("fixture_label"));
}

#[tokio::test]
async fn completed_pass_persists_note_and_counts_once() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let session = Uuid::from_u128(108);
    for expected in [Some(json!(true)), None] {
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        let result = driver
            .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
            .await
            .expect("fixture pass");
        assert_eq!(result.eager_changes.get("fixture_seen"), expected.as_ref());
        assert_eq!(admission.0, 1);
    }
    assert_eq!(probe.variables().get("fixture_seen"), Some(&json!(true)));
    assert_eq!(
        probe.trace()[1].variables.get("fixture_seen"),
        Some(&json!(true))
    );
    let total: u64 = driver
        .outcome_snapshot()
        .values()
        .map(|c| c.zero_match + c.matched_allow + c.mutating + c.block)
        .sum();
    assert_eq!(total, 2);
}

#[tokio::test]
async fn unavailable_source_is_a_typed_nonverdict() {
    let probe = Arc::new(Probe::default());
    probe.unavailable.store(true, Ordering::SeqCst);
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    assert!(matches!(
        driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(109)),
                &classes,
                &mut admission
            ))
            .await,
        Err(DriverError::DefinitionsUnavailable)
    ));
    assert!(probe.variables().is_empty());
    assert!(driver.outcome_snapshot().is_empty());
}

#[tokio::test]
async fn spawned_agent_fact_comes_from_the_session_snapshot() {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("is_spawned_agent".into(), json!(true));
    let driver = subject(
        vec![],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    assert!(
        driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(110)),
                &classes,
                &mut admission
            ))
            .await
            .is_ok()
    );
    assert!(probe.trace()[0].is_spawned_agent);
}

#[tokio::test]
async fn named_agent_definition_is_refused_before_the_pass() {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("_agent_type".into(), json!("fixture-definition"));
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    assert!(matches!(
        driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(111)),
                &classes,
                &mut admission
            ))
            .await,
        Err(DriverError::SeamUnavailable)
    ));
    assert!(probe.trace().is_empty());
    assert_eq!(probe.loads.load(Ordering::SeqCst), 0);
    assert!(!probe.variables().contains_key("fixture_seen"));
}

/// A store whose every load fails with the given error and counts in its own counter;
/// merges land in `probe.persisted`.
struct FailedLoad(Arc<Probe>, DriverError, Arc<AtomicUsize>);

impl DriverStore for FailedLoad {
    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.2.fetch_add(1, Ordering::SeqCst);
        Box::pin(ready(Err(self.1)))
    }
    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        changes: &'a Map<String, Value>,
        _claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        let mut persisted = self.0.persisted.lock().expect("fixture variables");
        persisted.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
        Box::pin(ready(Ok(())))
    }
    fn audit<'a>(&'a self, _session_id: Uuid, _records: &'a [RuleAuditRecord]) -> BoxFut<'a, ()> {
        Box::pin(ready(()))
    }
}

fn failed_load_subject(
    probe: &Arc<Probe>,
    error: DriverError,
) -> (impl RuleDriver, Arc<AtomicUsize>) {
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("fixture_prior".into(), json!("kept"));
    let session_loads = Arc::new(AtomicUsize::new(0));
    let driver = subject_with_store(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
        FailedLoad(probe.clone(), error, session_loads.clone()),
    );
    (driver, session_loads)
}

// hooks.py:387-412,838: off stop, a failed load continues with empty variables and no merge.
#[tokio::test]
async fn failed_load_off_stop_runs_the_pass_without_merging() {
    let probe = Arc::new(Probe::default());
    let (driver, session_loads) = failed_load_subject(&probe, DriverError::SeamUnavailable);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::AfterAgent;
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(112)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("a failed load off stop still evaluates");
    assert_eq!(admission.0, 1);
    assert_eq!(session_loads.load(Ordering::SeqCst), 1);
    assert_eq!(probe.trace().len(), 1);
    assert!(probe.trace()[0].variables.is_empty());
    assert!(result.eager_changes.is_empty());
    assert_eq!(
        probe.variables(),
        Map::from_iter([("fixture_prior".to_owned(), json!("kept"))])
    );
    let total: u64 = driver
        .outcome_snapshot()
        .values()
        .map(|c| c.zero_match + c.matched_allow + c.mutating + c.block)
        .sum();
    assert_eq!(total, 1);
}

// hooks.py:385-386: a database timeout re-raises on every event, before the stop branch.
#[tokio::test]
async fn load_deadline_off_stop_is_not_a_continue() {
    let probe = Arc::new(Probe::default());
    let (driver, _) = failed_load_subject(&probe, DriverError::DeadlineExceeded);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::AfterAgent;
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(113)),
            &classes,
            &mut admission,
        ))
        .await;
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert_eq!(admission.0, 1);
    assert!(probe.trace().is_empty());
    assert!(!probe.variables().contains_key("fixture_seen"));
    assert!(driver.outcome_snapshot().is_empty());
}

#[tokio::test]
async fn load_deadline_on_stop_is_not_a_stop_refusal() {
    let probe = Arc::new(Probe::default());
    let (driver, _) = failed_load_subject(&probe, DriverError::DeadlineExceeded);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::Stop;
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(114)),
            &classes,
            &mut admission,
        ))
        .await;
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert_eq!(admission.0, 1);
    assert!(probe.trace().is_empty());
    assert!(!probe.variables().contains_key("fixture_seen"));
    assert!(driver.outcome_snapshot().is_empty());
}

/// A store that records the claim inputs of every merge; its loads return `load`.
struct ClaimRecorder {
    load: Result<(), DriverError>,
    merges: Arc<std::sync::Mutex<Vec<ClaimMerge>>>,
}

impl DriverStore for ClaimRecorder {
    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(ready(self.load.map(|()| Map::new())))
    }
    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        _changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        self.merges
            .lock()
            .expect("fixture merges")
            .push(claims.clone());
        Box::pin(ready(Ok(())))
    }
    fn audit<'a>(&'a self, _session_id: Uuid, _records: &'a [RuleAuditRecord]) -> BoxFut<'a, ()> {
        Box::pin(ready(()))
    }
}

/// A scripted lifecycle that reports the given changes and observed claim id, with no pass.
struct ClaimOutcome {
    changes: Map<String, Value>,
    observed: Option<String>,
}

impl DriverLifecycle for ClaimOutcome {
    fn run<'a>(
        &'a self,
        _context: LifecycleContext<'a>,
        _pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<gobby_workflows::engine::driver::DriverOutcome, DriverError>> {
        Box::pin(ready(Ok(gobby_workflows::engine::driver::DriverOutcome {
            response: Default::default(),
            eager_changes: self.changes.clone(),
            staged_effects: Default::default(),
            outcome: gobby_workflows::engine::pass::Outcome::ZeroMatch,
            audit_records: Vec::new(),
            observed_claim_task_id: self.observed.clone(),
        })))
    }
}

/// The claim inputs of each merge one event makes, in order.
async fn claim_merges(
    kind: HookEventType,
    load: Result<(), DriverError>,
    changes: Map<String, Value>,
    observed: Option<&str>,
) -> Vec<ClaimMerge> {
    let merges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver = subject_with_store(
        Vec::new(),
        Arc::new(Probe::default()),
        Arc::new(ClaimOutcome {
            changes,
            observed: observed.map(str::to_owned),
        }),
        ClaimRecorder {
            load,
            merges: merges.clone(),
        },
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = kind;
    let mut admission = Admission(0);
    driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(120)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture claim event evaluates");
    merges.lock().expect("fixture merges").clone()
}

fn claim_note() -> Map<String, Value> {
    Map::from_iter([("fixture_claim_note".to_owned(), json!("set"))])
}

// hooks.py:849-851: the merge reconciles claims on session start and on a turn end
// (`_is_turn_end_event`, :75-77: AfterAgent and Stop), and on no other event.
#[tokio::test]
async fn merge_reconciles_claims_on_session_start_and_turn_end() {
    let kinds = [
        HookEventType::SessionStart,
        HookEventType::AfterAgent,
        HookEventType::Stop,
        HookEventType::SessionEnd,
        HookEventType::BeforeAgent,
        HookEventType::BeforeTool,
        HookEventType::AfterTool,
        HookEventType::SubagentStop,
        HookEventType::StopFailure,
        HookEventType::PreCompact,
    ];
    let mut observed = Vec::new();
    for kind in kinds {
        observed.push((kind, claim_merges(kind, Ok(()), claim_note(), None).await));
    }
    let expected: Vec<_> = kinds
        .into_iter()
        .map(|kind| {
            let reconcile = matches!(
                kind,
                HookEventType::SessionStart | HookEventType::AfterAgent | HookEventType::Stop
            );
            (
                kind,
                vec![ClaimMerge {
                    reconcile,
                    observed_claim_task_id: None,
                }],
            )
        })
        .collect();
    assert_eq!(observed, expected);
}

// hooks.py:849: the merge carries the claim id the observer saw (observers.py:256).
#[tokio::test]
async fn merge_carries_the_observed_claim_task_id() {
    let merges = claim_merges(
        HookEventType::AfterTool,
        Ok(()),
        claim_note(),
        Some("fixture-claim-task"),
    )
    .await;
    assert_eq!(
        merges,
        vec![ClaimMerge {
            reconcile: false,
            observed_claim_task_id: Some("fixture-claim-task".into()),
        }]
    );
}

// Born passing. hooks.py:844 merges only a non-empty change set, so an observed id or a turn
// end alone makes no merge call (state_manager.py:560-561); a failed load merges nothing
// (hooks.py:838).
#[tokio::test]
async fn born_passing_no_claim_merge_without_changes_or_after_a_failed_load() {
    let cases = [
        (
            "no changes, observed id",
            HookEventType::AfterTool,
            Ok(()),
            Map::new(),
        ),
        (
            "no changes, turn end",
            HookEventType::Stop,
            Ok(()),
            Map::new(),
        ),
        (
            "failed load",
            HookEventType::AfterAgent,
            Err(DriverError::SeamUnavailable),
            claim_note(),
        ),
    ];
    let mut observed = Vec::new();
    for (label, kind, load, changes) in cases {
        let merges = claim_merges(kind, load, changes, Some("fixture-claim-task")).await;
        observed.push((label, merges));
    }
    let expected: Vec<(&str, Vec<ClaimMerge>)> = vec![
        ("no changes, observed id", vec![]),
        ("no changes, turn end", vec![]),
        ("failed load", vec![]),
    ];
    assert_eq!(observed, expected);
}
