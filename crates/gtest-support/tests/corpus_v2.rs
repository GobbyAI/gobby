//! The request target the v2 sender writes for a case request's query values.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use gobby_test_support::corpus_v2::{read_json, request_target};
use serde_json::json;

/// Shared with the harness recorder: each row's query and the pairs its HTTP client puts on the
/// wire for it.
const VECTORS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/query_value_vectors.json"
);

/// Percent-decode one query component; `+` is a space, as a form decoder reads it.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).expect("ascii escape");
                out.push(u8::from_str_radix(hex, 16).expect("hex escape"));
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).expect("utf-8 query")
}

/// The decoded (key, value) pairs of a target's query, in order.
fn query_pairs(target: &str) -> Vec<(String, String)> {
    let Some((_, query)) = target.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
        .collect()
}

#[test]
fn request_target_takes_scalar_and_list_query_values() {
    let file = read_json(Path::new(VECTORS));
    let vectors = file["vectors"].as_array().expect("vectors list");
    assert!(
        !vectors.is_empty(),
        "the shared query vector file holds no rows"
    );
    for vector in vectors {
        let name = vector["name"].as_str().expect("row name");
        let request = json!({"path": "/probe", "query": vector["query"]});
        let Ok(target) = catch_unwind(AssertUnwindSafe(|| request_target(&request))) else {
            panic!("row {name}: request_target refused a query value the recorder sends");
        };
        let expected: Vec<(String, String)> = vector["pairs"]
            .as_array()
            .expect("row pairs")
            .iter()
            .map(|pair| {
                let text = |index: usize| pair[index].as_str().expect("pair text").to_owned();
                (text(0), text(1))
            })
            .collect();
        assert!(target.starts_with("/probe"), "row {name}: target {target}");
        assert_eq!(
            query_pairs(&target),
            expected,
            "row {name}: target {target}"
        );
    }
}

/// The text of a caught panic payload.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    payload
        .downcast_ref::<&str>()
        .map_or_else(String::new, |text| (*text).to_owned())
}

#[test]
fn request_target_refuses_a_number_the_python_sender_writes_differently() {
    let file = read_json(Path::new(VECTORS));
    let rows = file["refused"].as_array().expect("refused list");
    assert!(
        !rows.is_empty(),
        "the shared query vector file holds no refused rows"
    );
    let mut admitted = Vec::new();
    for row in rows {
        let name = row["name"].as_str().expect("row name");
        let key = row["key"].as_str().expect("row key");
        let request = json!({"path": "/probe", "query": row["query"]});
        match catch_unwind(AssertUnwindSafe(|| request_target(&request))) {
            Ok(target) => admitted.push(format!("{name}: wrote {target}")),
            Err(payload) => {
                let text = panic_text(payload.as_ref());
                let wanted = format!("query value for {key} is a number the Python sender writes");
                assert!(
                    text.contains(&wanted),
                    "row {name}: refusal {text:?} does not say {wanted:?}"
                );
            }
        }
    }
    assert!(
        admitted.is_empty(),
        "request_target admitted numbers it cannot write as the Python sender does: {admitted:?}"
    );
}

#[test]
#[should_panic(expected = "query value for shape_object is not a scalar or a list of scalars")]
fn request_target_refuses_an_object_query_value() {
    request_target(&json!({"path": "/probe", "query": {"shape_object": {"a": 1}}}));
}

#[test]
#[should_panic(expected = "query value for shape_nested is not a scalar or a list of scalars")]
fn request_target_refuses_a_nested_list_query_value() {
    request_target(&json!({"path": "/probe", "query": {"shape_nested": ["x", ["a"]]}}));
}

#[test]
#[should_panic(expected = "query value for shape_listed is not a scalar or a list of scalars")]
fn request_target_refuses_an_object_inside_a_list_query_value() {
    request_target(&json!({"path": "/probe", "query": {"shape_listed": [{"a": 1}]}}));
}
