use serde_json::{Map, Value as Json, json};

use super::tool_outcomes_tests::evaluate_with_facts;
use crate::condition::value::Value;
use crate::condition::{Cause, ConditionError, Deterministic};

/// Each helper and the fact it answers from (`engine/templating.py:95-99`).
const HELPERS: [(&str, &str); 3] = [
    ("has_active_agent_wait", "_has_active_agent_wait"),
    (
        "has_active_coordination_wait",
        "_has_active_coordination_wait",
    ),
    ("has_durable_stop_wait", "_has_durable_stop_wait"),
];

async fn evaluate(
    expression: &str,
    facts: &[(&str, bool)],
    variables: &[(&str, bool)],
) -> Result<Value, ConditionError> {
    let map = |entries: &[(&str, bool)]| -> Map<String, Json> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), json!(value)))
            .collect()
    };
    evaluate_with_facts(
        expression,
        &Map::new(),
        &Map::new(),
        &map(facts),
        &map(variables),
    )
    .await
}

fn is_helper_failure(answer: &Result<Value, ConditionError>) -> bool {
    matches!(
        answer,
        Err(ConditionError::Deterministic(Deterministic {
            cause: Cause::Helper,
            ..
        }))
    )
}

#[tokio::test]
async fn wait_helpers_answer_from_their_own_fact() {
    for (helper, fact) in HELPERS {
        for expected in [true, false] {
            // The other two facts and a stored variable of the same name say the opposite.
            let facts = HELPERS.map(|(_, name)| (name, (name == fact) == expected));
            let answer = evaluate(&format!("{helper}()"), &facts, &[(fact, !expected)]).await;
            assert!(
                matches!(&answer, Ok(Value::Bool(value)) if *value == expected),
                "{helper} with {fact} {expected}: {answer:?}"
            );
        }
    }
}

/// Python fills every fact before the pass. Without one the helper refuses, and a stored
/// variable of that name does not answer for it.
#[tokio::test]
async fn wait_helpers_refuse_without_their_fact() {
    for (helper, fact) in HELPERS {
        let others: Vec<_> = HELPERS
            .iter()
            .filter(|(_, name)| *name != fact)
            .map(|(_, name)| (*name, true))
            .collect();
        let answer = evaluate(&format!("{helper}()"), &others, &[(fact, true)]).await;
        assert!(is_helper_failure(&answer), "{helper}: {answer:?}");
    }
}

/// The Python helpers are lambdas without parameters.
#[tokio::test]
async fn wait_helpers_take_no_argument() {
    for (helper, fact) in HELPERS {
        for arguments in ["1", "session_id='a'"] {
            let answer = evaluate(&format!("{helper}({arguments})"), &[(fact, true)], &[]).await;
            assert!(
                is_helper_failure(&answer),
                "{helper}({arguments}): {answer:?}"
            );
        }
    }
}
