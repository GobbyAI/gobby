//! Ordinary capacity snapshots replayed against the recorded Python oracle.

use serde_json::{Value, json};

/// Test-local representation of the baseline without a native capacity service.
/// Replace this adapter with the native service in the green commit.
fn usage_scenario(inputs: &Value) -> Vec<Value> {
    inputs["steps"]
        .as_array()
        .expect("recorded scenario steps")
        .iter()
        .filter_map(|step| {
            let provider = step["provider"].as_str()?.trim().to_lowercase();
            if provider.is_empty() {
                return None;
            }
            Some(json!({
                "step": step,
                "answer": {
                    "provider": provider,
                    "supported": false,
                    "state": "unknown",
                    "observed_at": null,
                    "windows": [],
                    "reason": "provider capacity service unavailable",
                    "source_version": null,
                    "details": {},
                },
            }))
        })
        .collect()
}

#[test]
fn usage_matches_python() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/fixtures/ai_1c/quota.json"
    ))
    .expect("recorded quota corpus");
    let cases = corpus["cases"].as_array().expect("quota cases");
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    for id in [
        "capacity_get_fresh",
        "capacity_get_no_reporter_persisted",
        "capacity_get_no_reporter_empty",
    ] {
        let case = cases
            .iter()
            .find(|case| case["id"] == id)
            .expect("required recorded case");
        let answers: Vec<_> = case["expect"]["result"]["steps"]
            .as_array()
            .expect("recorded results")
            .iter()
            .filter(|step| step.get("answer").is_some())
            .cloned()
            .collect();
        assert!(!answers.is_empty(), "positive results for {id}");
        expected.push((id, answers));
        actual.push((id, usage_scenario(&case["kwargs"])));
    }
    assert_eq!(actual, expected, "ordinary capacity snapshot replay");
}
