use serde_json::json;

use super::{HistoryQuery, read_query};

const PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";

fn query(after_seq: i32, limit: i64) -> Result<HistoryQuery, Vec<serde_json::Value>> {
    Ok(HistoryQuery { after_seq, limit })
}

// Answers recorded from FastAPI's `Query(default=0, ge=0)` and `Query(default=500, ge=1, le=1000)`.
#[test]
fn accepted_queries_match_fastapi() {
    for (text, expected) in [
        (None, query(0, 500)),
        (Some("limit=%205%20"), query(0, 5)),
        (Some("limit=1.0"), query(0, 1)),
        (Some("limit=1_0"), query(0, 10)),
        (Some("limit=%2B5"), query(0, 5)),
        (Some("limit=05"), query(0, 5)),
        (Some("limit=5&limit=7"), query(0, 7)),
        (Some("after_seq=-0"), query(0, 500)),
        (
            Some("after_seq=99999999999999999999999"),
            query(i32::MAX, 500),
        ),
        (Some("after_seq=2147483648"), query(i32::MAX, 500)),
        (Some("other=x&after_seq=3"), query(3, 500)),
    ] {
        assert_eq!(read_query(text), expected, "{text:?}");
    }
}

#[test]
fn refused_queries_match_fastapi() {
    let parsing = |name: &str, input: &str| json!({"type": "int_parsing", "loc": ["query", name], "msg": PARSING, "input": input});
    let ge = |name: &str, input: &str, bound: i64| {
        json!({"type": "greater_than_equal", "loc": ["query", name],
            "msg": format!("Input should be greater than or equal to {bound}"),
            "input": input, "ctx": {"ge": bound}})
    };
    let le = json!({"type": "less_than_equal", "loc": ["query", "limit"],
        "msg": "Input should be less than or equal to 1000", "input": "1001", "ctx": {"le": 1000}});
    for (text, expected) in [
        ("limit=0", vec![ge("limit", "0", 1)]),
        ("limit=-0", vec![ge("limit", "-0", 1)]),
        ("limit=1001", vec![le.clone()]),
        ("limit=abc", vec![parsing("limit", "abc")]),
        ("limit=1.5", vec![parsing("limit", "1.5")]),
        ("limit=1.", vec![parsing("limit", "1.")]),
        ("limit=", vec![parsing("limit", "")]),
        ("limit=0x10", vec![parsing("limit", "0x10")]),
        ("limit=%EF%BC%95", vec![parsing("limit", "\u{ff15}")]),
        ("after_seq=1e3", vec![parsing("after_seq", "1e3")]),
        ("after_seq=-1", vec![ge("after_seq", "-1", 0)]),
        (
            "limit=0&after_seq=-1",
            vec![ge("after_seq", "-1", 0), ge("limit", "0", 1)],
        ),
    ] {
        assert_eq!(read_query(Some(text)), Err(expected), "{text}");
    }
}
