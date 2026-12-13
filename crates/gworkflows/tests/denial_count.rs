//! The denial count a step instance keeps
//! (`src/gobby/workflows/engine/enforcement_checks.py:206-358`).

use gobby_workflows::engine::denial_count::{CountedDenial, CountedRun};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{DenialRecord, EnforcementDenial};
use serde_json::{Map, Value, json};

const ENTERED: &str = "2026-12-12T08:00:00.000250+00:00";
const RULE: &str = "sample-block";
const TARGET: &str = "tool:edit";

fn run() -> CountedRun {
    CountedRun {
        run_id: "run-1".to_owned(),
        interactive: false,
        instance_id: "instance-1".to_owned(),
        agent_name: "quartz".to_owned(),
        step_name: "polish".to_owned(),
        step_entered_at: Some(ENTERED.to_owned()),
        total_action_count: 7,
    }
}

fn denial(rule: &'static str, target: &str) -> EnforcementDenial {
    EnforcementDenial {
        rule_name: "fixture-enforcement",
        reason: "Refused.".to_owned(),
        record: DenialRecord {
            rule,
            target: target.to_owned(),
            mcp_key: Some("Notes:Erase".to_owned()),
        },
    }
}

/// The key `run()` counts a denial under. `target` is already escaped as `json.dumps` writes it.
fn key(rule: &str, target: &str) -> String {
    format!(
        r#"{{"agent_run_id":"run-1","rule":"{rule}","step_revision":"{ENTERED}","target":"{target}","workflow_instance_id":"instance-1"}}"#
    )
}

fn scope() -> Value {
    json!({
        "agent_run_id": "run-1",
        "workflow_instance_id": "instance-1",
        "step_revision": ENTERED,
    })
}

/// An instance's variables with this stored count state beside an unrelated one.
fn stored(state: Value) -> Map<String, Value> {
    let mut variables = Map::new();
    variables.insert("sample_note".to_owned(), json!("kept"));
    variables.insert("_enforcement_denial_counts".to_owned(), state);
    variables
}

/// An instance's variables with these counts in the scope of `run()`.
fn counted<const N: usize>(counts: [(String, Value); N]) -> Map<String, Value> {
    stored(json!({"scope": scope(), "counts": Map::from_iter(counts)}))
}

fn plain() -> Map<String, Value> {
    Map::from_iter([("sample_note".to_owned(), json!("kept"))])
}

fn unchanged() -> CountedDenial {
    CountedDenial {
        reason: "Refused.".to_owned(),
        terminal_error: None,
    }
}

fn terminal() -> CountedDenial {
    CountedDenial {
        reason: "Refused.\nThe third identical denial transitioned agent run run-1 to a terminal \
                 blocked state. The guarded step was not advanced."
            .to_owned(),
        terminal_error: Some(
            "Agent run blocked after 3 identical enforcement denials: workflow=quartz, \
             step=polish, rule=sample-block, target=tool:edit"
                .to_owned(),
        ),
    }
}

/// :261-283: the third identical denial ends the run, and so does each one after it.
#[test]
fn third_identical_denial_ends_the_run() {
    let mut variables = plain();
    let answers: Vec<_> = (0..4)
        .map(|_| run().count(&mut variables, &denial(RULE, TARGET)))
        .collect();
    assert_eq!(
        (answers, variables),
        (
            vec![
                Ok(unchanged()),
                Ok(unchanged()),
                Ok(terminal()),
                Ok(terminal())
            ],
            counted([(key(RULE, TARGET), json!(4))]),
        )
    );
}

/// :269-272: an interactive run is counted and never ended.
#[test]
fn interactive_run_outlives_its_denials() {
    let run = CountedRun {
        interactive: true,
        ..run()
    };
    let mut variables = plain();
    let answers: Vec<_> = (0..4)
        .map(|_| run.count(&mut variables, &denial(RULE, TARGET)))
        .collect();
    assert_eq!(
        (answers, variables),
        (
            vec![Ok(unchanged()); 4],
            counted([(key(RULE, TARGET), json!(4))]),
        )
    );
}

/// :252-266: each rule and target has a count of its own, under one key text.
#[test]
fn denials_are_counted_by_rule_and_target() {
    let mut variables = plain();
    let answers: Vec<_> = [
        denial(RULE, TARGET),
        denial("sample-allowlist", TARGET),
        denial(RULE, "variable:\"café\""),
        denial(RULE, TARGET),
    ]
    .iter()
    .map(|denial| run().count(&mut variables, denial))
    .collect();
    assert_eq!(
        (answers, variables),
        (
            vec![Ok(unchanged()); 4],
            counted([
                (key(RULE, TARGET), json!(2)),
                (key("sample-allowlist", TARGET), json!(1)),
                (key(RULE, "variable:\\\"caf\\u00e9\\\""), json!(1)),
            ]),
        )
    );
}

/// :207-222, :247-250: a count belongs to one run, instance and step entry. Another scope drops
/// every older count, and a state that cannot be read holds none.
#[test]
fn another_scope_starts_the_count_over() {
    let twice = || counted([(key(RULE, TARGET), json!(2))]);
    let fresh = |run_id: &str, instance_id: &str, revision: &str| {
        let key = format!(
            r#"{{"agent_run_id":"{run_id}","rule":"{RULE}","step_revision":"{revision}","target":"{TARGET}","workflow_instance_id":"{instance_id}"}}"#
        );
        stored(json!({
            "scope": {
                "agent_run_id": run_id,
                "workflow_instance_id": instance_id,
                "step_revision": revision,
            },
            "counts": {key: 1},
        }))
    };
    let restarted = || (unchanged(), fresh("run-1", "instance-1", ENTERED));
    let uncounted = || CountedRun {
        step_entered_at: None,
        ..run()
    };
    let rows = [
        (
            run(),
            twice(),
            (terminal(), counted([(key(RULE, TARGET), json!(3))])),
        ),
        (
            CountedRun {
                run_id: "run-2".to_owned(),
                ..run()
            },
            twice(),
            (unchanged(), fresh("run-2", "instance-1", ENTERED)),
        ),
        (
            CountedRun {
                instance_id: "instance-2".to_owned(),
                ..run()
            },
            twice(),
            (unchanged(), fresh("run-1", "instance-2", ENTERED)),
        ),
        (
            CountedRun {
                step_entered_at: Some("2026-12-12T09:00:00+00:00".to_owned()),
                ..run()
            },
            twice(),
            (
                unchanged(),
                fresh("run-1", "instance-1", "2026-12-12T09:00:00+00:00"),
            ),
        ),
        // Without an entry time, the step and its action count stand for it.
        (
            uncounted(),
            twice(),
            (unchanged(), fresh("run-1", "instance-1", "polish:7")),
        ),
        (
            CountedRun {
                total_action_count: 8,
                ..uncounted()
            },
            fresh("run-1", "instance-1", "polish:7"),
            (unchanged(), fresh("run-1", "instance-1", "polish:8")),
        ),
        (run(), stored(json!("text")), restarted()),
        (
            run(),
            stored(json!({"counts": {key(RULE, TARGET): 2}})),
            restarted(),
        ),
        (run(), stored(json!({"scope": scope()})), restarted()),
        (
            run(),
            stored(json!({"scope": scope(), "counts": [2]})),
            restarted(),
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (run, mut variables, (answer, after)) in rows {
        let case = format!("{run:?} on {variables:?}");
        let counted = run.count(&mut variables, &denial(RULE, TARGET));
        actual.push((case.clone(), counted, variables));
        expected.push((case, Ok(answer), after));
    }
    assert_eq!(actual, expected);
}

/// A stored count that is not an integer, or has no successor, gives the call no answer and
/// changes nothing. Python's `int()` (:261) reads some of these and raises on the rest.
#[test]
fn unreadable_count_has_no_answer() {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for count in [
        json!("2"),
        json!(2.5),
        json!(2.0),
        json!(true),
        json!(null),
        json!([2]),
        json!(i64::MAX),
    ] {
        let before = counted([(key(RULE, TARGET), count.clone())]);
        let mut variables = before.clone();
        let answer = run().count(&mut variables, &denial(RULE, TARGET));
        actual.push((count.clone(), answer, variables));
        expected.push((count, Err(DriverError::InputUnavailable), before));
    }
    assert_eq!(actual, expected);
}

/// :320-358: an admitted call drops its target's count under every rule, in its own scope only.
#[test]
fn admitted_target_drops_only_its_own_counts() {
    let edit = || (key(RULE, TARGET), json!(2));
    let edit_unlisted = || (key("sample-allowlist", TARGET), json!(1));
    let write = || (key(RULE, "tool:write"), json!(1));
    let text = || ("not json".to_owned(), json!(1));
    let list = || (r#"["tool:edit"]"#.to_owned(), json!(1));
    let elsewhere = || {
        stored(json!({
            "scope": {
                "agent_run_id": "run-0",
                "workflow_instance_id": "instance-1",
                "step_revision": ENTERED,
            },
            "counts": Map::from_iter([edit()]),
        }))
    };
    let same = |variables: Map<String, Value>| (variables.clone(), false, variables);
    let rows = [
        (
            counted([edit(), write(), edit_unlisted()]),
            true,
            counted([write()]),
        ),
        // The last count takes the variable with it.
        (counted([edit(), edit_unlisted()]), true, plain()),
        // A count that cannot be read is dropped like any other.
        (
            counted([(key(RULE, TARGET), json!(null)), write()]),
            true,
            counted([write()]),
        ),
        // A key that names no target stays.
        (
            counted([text(), edit(), list()]),
            true,
            counted([text(), list()]),
        ),
        same(counted([write()])),
        same(counted([])),
        same(elsewhere()),
        same(plain()),
        same(stored(json!("text"))),
        same(stored(json!({"scope": scope(), "counts": [2]}))),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (mut variables, changed, after) in rows {
        let case = format!("{variables:?}");
        let cleared = run().clear(&mut variables, TARGET);
        actual.push((case.clone(), cleared, variables));
        expected.push((case, changed, after));
    }
    assert_eq!(actual, expected);
}
