#[path = "support/driver_cases.rs"]
pub mod driver_cases;

use driver_cases::*;
use gobby_workflows::{
    definitions::RuleTriggerEvent,
    engine::{
        driver::{DriverError, RuleDriver},
        tool_class::ToolClassPolicy,
    },
    event::SessionSource,
};
use serde_json::json;
use std::{
    future::Future,
    pin::pin,
    sync::{Arc, atomic::Ordering},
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
