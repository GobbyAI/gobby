//! The `post_answer_wait` case key on the Rust side: the loader reads the shared shape vectors
//! (`tests/contracts/catalog/post_answer_wait_vectors.json`, also read by the Python loader test)
//! and accepts or refuses each with the same text as the Python loader. The proxy self-replay
//! rebuilds a case's deltas from its recording, so it never polls the declared condition; the
//! full-daemon leg that observes the database owns that wait. Every table, column and path in the
//! vectors is synthetic.

use serde_json::{Map, Value};

use super::corpus::parse_case;
use super::corpus_pilot::V3_KEY_ORDER;
use super::{contracts_dir, read_value};

const WAIT_KEY: &str = "post_answer_wait";
/// The pilot case each vector's wait is set on; the Python loader test reads the same case.
const BASE_CASE: &str = "tasks_http_create_large_body.json";
/// The wait sits after the case's side effects, just before this key in the loader's key order.
const WAIT_BEFORE: &str = "cors_headers";
/// The vectors the shared file holds.
const VECTOR_COUNT: usize = 20;

fn vectors() -> Vec<Value> {
    let file = read_value(&contracts_dir().join("catalog/post_answer_wait_vectors.json"));
    file["vectors"].as_array().expect("vectors").clone()
}

/// The base case with `wait` under the wait key, every key in the loader's order.
fn with_wait(wait: &Value) -> Value {
    let case = read_value(&contracts_dir().join("v3").join(BASE_CASE));
    let mut ordered = Map::new();
    for key in V3_KEY_ORDER {
        if key == WAIT_BEFORE {
            ordered.insert(WAIT_KEY.to_owned(), wait.clone());
        }
        if let Some(item) = case.get(key) {
            ordered.insert(key.to_owned(), item.clone());
        }
    }
    Value::Object(ordered)
}

#[test]
fn post_answer_wait_vectors_load_through_corpus_rs() {
    let vectors = vectors();
    let mut problems = Vec::new();
    for vector in &vectors {
        let id = vector["id"].as_str().unwrap_or("vector");
        let parsed = parse_case(&with_wait(&vector["wait"]));
        match (vector["refusal"].as_str(), parsed) {
            (None, Ok(_)) => {}
            (Some(refusal), Err(error)) if error.to_string().contains(refusal) => {}
            (expected, Ok(_)) => problems.push(format!("{id}: accepted, expected {expected:?}")),
            (expected, Err(error)) => {
                problems.push(format!("{id}: refused with {error}, expected {expected:?}"));
            }
        }
    }
    assert_eq!(
        vectors.len(),
        VECTOR_COUNT,
        "the vector file has {VECTOR_COUNT} vectors"
    );
    assert!(
        problems.is_empty(),
        "{} of {} post_answer_wait vectors do not load as the Python loader loads them: {problems:?}",
        problems.len(),
        vectors.len()
    );
}
