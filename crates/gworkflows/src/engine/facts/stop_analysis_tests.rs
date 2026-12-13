use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{
    CACHE_KEY, StopAnalysis, StopAnalysisUnavailable, StopDecision, analysis_cache_key,
    analyze_stop, analyze_stop_decision,
};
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
    let result = analyze_stop_decision(
        &reads,
        &input.session_id,
        &input.event_data,
        &input.variables,
        arm_time(&input.boot_at).expect("valid scripted boot timestamp"),
    )
    .await;
    let (actual, cache_key) = match result {
        StopDecision::Cached {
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
        StopDecision::Fresh {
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

#[derive(Deserialize)]
struct EvidenceCase {
    name: String,
    session_id: String,
    event_data: Value,
    variables: Map<String, Value>,
    boot_at: Value,
    project_path: Option<String>,
    event_project_id: Option<String>,
    execution_home: Option<String>,
    cache_hit: bool,
    steps: VecDeque<Step>,
    answer: Value,
}

#[tokio::test]
async fn stop_analysis_reads_match_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/stop_analysis_reads.jsonl");
    let mut cases: Vec<EvidenceCase> = fixture
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid stop evidence row"))
        .collect();
    assert_eq!(cases.len(), 26);
    // Compare a successful advance first so the evidence stub fails on its answer.
    let first = cases
        .iter()
        .position(|case| case.name == "clean_turn_returns_new_boundary")
        .expect("boundary advancement case");
    cases.swap(0, first);
    for mut case in cases {
        let boot_at = arm_time(&case.boot_at).expect("valid scripted boot timestamp");
        if case.cache_hit {
            let message = case.event_data["last_assistant_message"].as_str().unwrap();
            let prompt = case.variables["_current_user_prompt"].as_str().unwrap();
            let key = analysis_cache_key(message, prompt, &case.variables, None, boot_at);
            case.variables.insert(CACHE_KEY.into(), Value::String(key));
        }
        let reads = FakeReads {
            name: &case.name,
            steps: Mutex::new(case.steps),
        };
        let result = analyze_stop(
            &reads,
            &case.session_id,
            &case.event_data,
            &case.variables,
            case.project_path.as_deref(),
            case.event_project_id.as_deref(),
            case.execution_home.as_deref(),
            boot_at,
        )
        .await;
        assert_eq!(evidence_answer(result), case.answer, "{}", case.name);
        let remaining = reads.steps.into_inner().expect("unpoisoned scripted reads");
        if let Some(step) = remaining.front() {
            panic!("{}: unread call {}", case.name, step.call);
        }
    }
}

fn evidence_answer(result: StopAnalysis) -> Value {
    match result {
        StopAnalysis::Cached {
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
        } => serde_json::json!({
            "kind": "cached",
            "shirk": shirk,
            "shirk_confirmed": shirk_confirmed,
            "terminal_validation_failures": terminal_validation_failures,
            "boundary": null,
            "releases": [],
        }),
        StopAnalysis::Fresh {
            cache_key,
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
            boundary,
            releases,
        } => {
            assert!(!cache_key.is_empty(), "fresh analysis supplies a cache key");
            let releases: Vec<_> = releases
                .into_iter()
                .map(|release| {
                    serde_json::json!({
                        "owner_session_id": release.owner_session_id,
                        "checkout_root": release.checkout_root,
                        "paths": release.paths,
                    })
                })
                .collect();
            serde_json::json!({
                "kind": "fresh",
                "shirk": shirk,
                "shirk_confirmed": shirk_confirmed,
                "terminal_validation_failures": terminal_validation_failures,
                "boundary": boundary,
                "releases": releases,
            })
        }
        StopAnalysis::Unavailable(reason) => {
            let reason = match reason {
                StopAnalysisUnavailable::MetadataReadRefused => {
                    serde_json::json!({"kind": "metadata_read_refused"})
                }
                StopAnalysisUnavailable::InvalidDetectionField(field) => {
                    serde_json::json!({"kind": "invalid_detection_field", "field": field})
                }
            };
            serde_json::json!({"kind": "unavailable", "reason": reason})
        }
    }
}
