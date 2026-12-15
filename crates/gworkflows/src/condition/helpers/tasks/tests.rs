use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value as Json;

use super::*;
use crate::condition::rule_queries::{QueryFuture, TaskRecord};

#[derive(Deserialize)]
struct Case {
    label: String,
    name: String,
    positional: Vec<Json>,
    keywords: Vec<(String, Json)>,
    python: PythonAnswer,
    calls: Vec<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PythonAnswer {
    Value { value: bool },
    Error { error: PythonError },
}

#[derive(Debug, Deserialize)]
enum PythonError {
    ReadError,
    TypeError,
}

#[derive(Default)]
struct ScriptedTaskQueries(Vec<Vec<String>>);

impl TaskQueries for ScriptedTaskQueries {
    fn task_id<'a>(&'a mut self, _reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async { Err(HelperError::Seam) })
    }

    fn task<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<TaskRecord>> {
        self.0.push(vec!["task".into(), reference.into()]);
        Box::pin(async move {
            let task = match reference {
                "#17" => TaskRecord {
                    has_linked_commits: false,
                    projected_state: "open".into(),
                    task_type: Some(" Bug ".into()),
                    labels: vec!["Ready".into()],
                },
                "linked" => TaskRecord {
                    has_linked_commits: true,
                    projected_state: "open".into(),
                    task_type: Some("feature".into()),
                    labels: vec!["Ready".into()],
                },
                "review" => TaskRecord {
                    has_linked_commits: false,
                    projected_state: "escalated".into(),
                    task_type: None,
                    labels: Vec::new(),
                },
                "unavailable" => return Err(HelperError::Seam),
                _ => return Ok(None),
            };
            Ok(Some(task))
        })
    }

    fn label_update_allowed<'a>(
        &'a mut self,
        session_id: &'a str,
        reference: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.0.push(vec![
            "label_update_allowed".into(),
            session_id.into(),
            reference.into(),
        ]);
        Box::pin(async move {
            match (session_id, reference) {
                ("caller", "#17") => Ok(true),
                ("caller", "unavailable") => Err(HelperError::Seam),
                ("caller", "deadline") => Err(HelperError::Deadline),
                ("caller", "cancelled") => Err(HelperError::Cancelled),
                _ => Ok(false),
            }
        })
    }
}

#[tokio::test]
async fn task_helpers_match_python_results_and_query_references() {
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/rule_1h/task_conditions.json"
    )))
    .expect("Python task condition oracle");
    let mut mismatches = Vec::new();
    for case in cases {
        let args = Args {
            positional: case
                .positional
                .iter()
                .map(|arg| Value::from_json(arg).expect("fixture positional argument"))
                .collect(),
            keywords: case
                .keywords
                .iter()
                .map(|(key, arg)| {
                    (
                        Arc::from(key.as_str()),
                        Value::from_json(arg).expect("fixture keyword argument"),
                    )
                })
                .collect(),
        };
        let mut queries = ScriptedTaskQueries::default();
        let actual = call_task_helper(&mut queries, &case.name, &args).await;
        let agrees = match (&case.python, &actual) {
            (PythonAnswer::Value { value }, Some(Ok(Value::Bool(actual)))) => value == actual,
            (
                PythonAnswer::Error {
                    error: PythonError::ReadError,
                },
                Some(Err(HelperError::Seam)),
            )
            | (
                PythonAnswer::Error {
                    error: PythonError::TypeError,
                },
                Some(Err(HelperError::Exception)),
            ) => true,
            _ => false,
        };
        if !agrees || queries.0 != case.calls {
            mismatches.push((case.label, case.python, actual, case.calls, queries.0));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn task_label_update_propagates_deadline_and_cancellation() {
    let mut queries = ScriptedTaskQueries::default();
    let mut failures = Vec::new();
    for reference in ["deadline", "cancelled"] {
        let tool_input = serde_json::json!({"task_id": reference, "labels": []});
        let args = Args {
            positional: vec![
                Value::Str(Arc::from("caller")),
                Value::from_json(&tool_input).expect("fixture label patch"),
            ],
            keywords: Vec::new(),
        };
        let actual = call_task_helper(&mut queries, "task_label_update_allowed", &args).await;
        if !matches!(
            (reference, &actual),
            ("deadline", Some(Err(HelperError::Deadline)))
                | ("cancelled", Some(Err(HelperError::Cancelled)))
        ) {
            failures.push((reference, actual));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
