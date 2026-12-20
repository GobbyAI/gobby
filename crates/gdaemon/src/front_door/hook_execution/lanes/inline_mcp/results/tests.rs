//! The shared results of cached inline calls: one run per call, and who is given its result.

use gobby_workflows::definitions::Delivery;
use serde_json::json;

use super::*;

const SESSION: Uuid = Uuid::from_u128(0xa1);
const OTHER_SESSION: Uuid = Uuid::from_u128(0xa2);

fn call(query: &str) -> InlineMcpCall {
    let Value::Object(arguments) = json!({ "query": query }) else {
        unreachable!("the arguments are an object")
    };
    InlineMcpCall {
        rule_id: Uuid::from_u128(0xc1),
        rule_name: "synthetic-rule".to_owned(),
        server: "synthetic-server".to_owned(),
        tool: "synthetic-tool".to_owned(),
        arguments,
        background: false,
        block_on_failure: false,
        block_on_success: false,
        timeout_seconds: None,
        success_variable: None,
        delivery: Delivery::Eager,
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

/// The run `lookup` starts for `key`, which nothing holds yet.
fn started(results: &Arc<InlineResults>, key: &CallKey) -> (Run, Running) {
    match results.lookup(key, soon()) {
        Lookup::Started(run, running) => (run, running),
        Lookup::Filled(_) | Lookup::Running(_) => panic!("the call was already held"),
    }
}

/// The result `lookup` holds for `key`, if any.
fn held(results: &Arc<InlineResults>, key: &CallKey) -> Option<Value> {
    match results.lookup(key, soon()) {
        Lookup::Filled(result) => Some(result),
        Lookup::Running(_) | Lookup::Started(..) => None,
    }
}

#[test]
fn one_run_answers_every_hook_of_its_session() {
    let results = Arc::new(InlineResults::default());
    let call = call("one");
    let key = CallKey::new(SESSION, &call);

    let (run, _running) = started(&results, &key);
    assert!(
        matches!(results.lookup(&key, soon()), Lookup::Running(_)),
        "a second hook joins the running call"
    );
    run.fill(json!("answer"));

    assert_eq!(
        results.settle(&key, &call),
        InlineMcpOutcome::Succeeded(json!("answer"))
    );
    assert_eq!(held(&results, &key), Some(json!("answer")));
    assert_eq!(results.take_late(SESSION), [], "nobody stopped waiting");
}

#[test]
fn another_session_or_other_arguments_share_nothing() {
    let results = Arc::new(InlineResults::default());
    started(&results, &CallKey::new(SESSION, &call("one")))
        .0
        .fill(json!("answer"));

    assert_eq!(
        held(&results, &CallKey::new(OTHER_SESSION, &call("one"))),
        None
    );
    assert_eq!(held(&results, &CallKey::new(SESSION, &call("two"))), None);
    assert_eq!(
        held(&results, &CallKey::new(SESSION, &call("one"))),
        Some(json!("answer"))
    );
}

#[test]
fn a_hook_that_stopped_waiting_is_owed_the_result_once() {
    let results = Arc::new(InlineResults::default());
    let call = call("one");
    let key = CallKey::new(SESSION, &call);

    let (run, _running) = started(&results, &key);
    assert_eq!(results.settle(&key, &call), InlineMcpOutcome::Pending);
    assert_eq!(results.take_late(SESSION), [], "the call still runs");
    run.fill(json!("answer"));

    assert_eq!(
        results.take_late(OTHER_SESSION),
        [],
        "another session is given nothing"
    );
    let late = LateMcpResult {
        call,
        result: json!("answer"),
    };
    assert_eq!(results.take_late(SESSION), [late]);
    assert_eq!(results.take_late(SESSION), [], "given once");
}

#[test]
fn a_result_a_later_hook_was_given_is_not_late_as_well() {
    let results = Arc::new(InlineResults::default());
    let call = call("one");
    let key = CallKey::new(SESSION, &call);

    let (run, _running) = started(&results, &key);
    assert_eq!(results.settle(&key, &call), InlineMcpOutcome::Pending);
    run.fill(json!("answer"));
    assert_eq!(held(&results, &key), Some(json!("answer")));

    assert_eq!(results.take_late(SESSION), []);
}

#[test]
fn a_run_that_ends_without_a_result_leaves_nothing() {
    let results = Arc::new(InlineResults::default());
    let call = call("one");
    let key = CallKey::new(SESSION, &call);

    let (run, _running) = started(&results, &key);
    assert_eq!(results.settle(&key, &call), InlineMcpOutcome::Pending);
    drop(run);

    assert_eq!(
        results.settle(&key, &call),
        InlineMcpOutcome::Failed("the call failed".to_owned())
    );
    assert_eq!(results.take_late(SESSION), []);
    // The next hook makes the call again.
    started(&results, &key).0.fill(json!("second answer"));
    assert_eq!(held(&results, &key), Some(json!("second answer")));
}

#[test]
fn an_expired_result_is_neither_held_nor_late() {
    let results = Arc::new(InlineResults::default());
    let call = call("one");
    let key = CallKey::new(SESSION, &call);
    let filled = |age: Duration| Filled {
        result: json!("answer"),
        at: Instant::now().checked_sub(age).expect("a recent instant"),
    };
    let put = |age: Duration| {
        let mut state = results.state();
        state.filled.put(key.clone(), filled(age));
        state.late.put(key.clone(), (call.clone(), filled(age)));
    };

    put(TTL + Duration::from_secs(1));
    assert_eq!(results.take_late(SESSION), []);
    assert_eq!(held(&results, &key), None);

    put(Duration::ZERO);
    assert_eq!(results.take_late(SESSION).len(), 1);
    assert_eq!(held(&results, &key), Some(json!("answer")));
}

#[test]
fn a_session_keeps_its_most_recently_used_results() {
    let results = Arc::new(InlineResults::default());
    let key = |at: usize| CallKey::new(SESSION, &call(&at.to_string()));
    for at in 0..MAX_PER_SESSION {
        started(&results, &key(at)).0.fill(json!(at));
    }
    // Using the oldest keeps it; the next oldest goes when one more arrives.
    assert_eq!(held(&results, &key(0)), Some(json!(0)));
    started(&results, &key(MAX_PER_SESSION))
        .0
        .fill(json!(MAX_PER_SESSION));

    assert_eq!(held(&results, &key(0)), Some(json!(0)));
    assert_eq!(held(&results, &key(1)), None);
    assert_eq!(
        held(&results, &key(MAX_PER_SESSION)),
        Some(json!(MAX_PER_SESSION))
    );
}

#[tokio::test(start_paused = true)]
async fn a_hook_waits_until_the_run_ends_or_its_deadline_passes() {
    let results = Arc::new(InlineResults::default());
    let key = CallKey::new(SESSION, &call("one"));
    let (run, running) = started(&results, &key);

    let before = tokio::time::Instant::now();
    running
        .clone()
        .wait(before.into_std() + Duration::from_secs(2))
        .await;
    let waited = before.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(3),
        "the deadline ends the wait: {waited:?}"
    );

    run.fill(json!("answer"));
    let before = tokio::time::Instant::now();
    running
        .wait(before.into_std() + Duration::from_secs(5))
        .await;
    assert_eq!(before.elapsed(), Duration::ZERO, "the run has ended");
}
