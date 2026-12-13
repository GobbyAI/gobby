use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{StopAnalysis, analyze_stop};
use crate::engine::facts::foreign_dirty_edit::ownership_oracle_tests::{FakeReads, Step};
use crate::engine::observers::arm_time;

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(flatten)]
    probe: Attempt,
    prime: Option<Attempt>,
}

#[derive(Deserialize)]
struct Attempt {
    input: Input,
    steps: VecDeque<Step>,
    answer: Answer,
}

#[derive(Deserialize)]
struct Input {
    session_id: String,
    boot_at: Value,
    event_data: Value,
    variables: Map<String, Value>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Answer {
    Cached {
        shirk: bool,
        shirk_confirmed: bool,
        terminal_validation_failures: Vec<String>,
    },
    Fresh {
        shirk: bool,
        shirk_confirmed: bool,
        needs_terminal_evidence: bool,
    },
}

async fn compare(name: &str, attempt: Attempt, prior_key: Option<String>) -> Option<String> {
    let Attempt {
        mut input,
        steps,
        answer,
    } = attempt;
    if let Some(key) = prior_key {
        input
            .variables
            .insert("_found_work_analysis_cache_key".into(), Value::String(key));
    }
    let reads = FakeReads {
        name,
        steps: Mutex::new(steps),
    };
    let result = analyze_stop(
        &reads,
        &input.session_id,
        &input.event_data,
        &input.variables,
        arm_time(&input.boot_at).expect("valid scripted boot timestamp"),
    )
    .await;
    let (actual, cache_key) = match result {
        StopAnalysis::Cached {
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
        } => (
            Answer::Cached {
                shirk,
                shirk_confirmed,
                terminal_validation_failures,
            },
            None,
        ),
        StopAnalysis::Fresh {
            cache_key,
            shirk,
            shirk_confirmed,
            needs_terminal_evidence,
        } => (
            Answer::Fresh {
                shirk,
                shirk_confirmed,
                needs_terminal_evidence,
            },
            Some(cache_key),
        ),
    };
    assert_eq!(actual, answer, "{name}");
    let remaining = reads.steps.into_inner().expect("unpoisoned scripted reads");
    if let Some(step) = remaining.front() {
        panic!("{name}: unread call {}", step.call);
    }
    cache_key
}

#[tokio::test]
async fn stop_analysis_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/stop_analysis.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let Case { name, probe, prime } =
            serde_json::from_str(line).expect("valid stop-analysis row");
        let prior_key = match prime {
            Some(prime) => Some(
                compare(&format!("{name} prime"), prime, None)
                    .await
                    .expect("prime misses cache"),
            ),
            None => None,
        };
        drop(compare(&name, probe, prior_key).await);
        compared += 1;
    }
    assert_eq!(compared, 43);
}
