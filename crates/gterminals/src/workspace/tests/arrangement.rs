//! Red 4a-prime: tab rebalance arithmetic against Python's `tab_arrangement` and
//! `balanced_layout` (`src/gobby/storage/workspace_layout.py:41-111`).
//!
//! Every expected value in `arrangement_cases.json` was produced by running those Python
//! functions; the fixture's `recorded` header names the source blob and the command, and
//! `record_arrangement_cases.py` beside it regenerates the file. Inputs are rebuilt here
//! exactly as the recorder builds them.

use serde_json::{Value, json};

use super::super::layout::{Arrangement, Layout};
use super::super::model::Error;

const CASES: &str = include_str!("arrangement_cases.json");
const RECORDED_CASES: usize = 134;

fn arrange(
    layout: Value,
    columns: i64,
    rows: Option<i64>,
    arrangement: &str,
) -> Result<Value, (String, String)> {
    let refusal = |error: Error| (error.code().to_owned(), error.to_string());
    // Python resolves the arrangement name before it reads the layout.
    let arrangement = Arrangement::try_from(arrangement).map_err(refusal)?;
    let layout: Layout = serde_json::from_value(layout).expect("fixture layout parses");
    let balanced = layout
        .balanced(columns, rows, arrangement)
        .map_err(refusal)?;
    Ok(serde_json::to_value(balanced).expect("layout serializes"))
}

fn pane_id(index: u64) -> String {
    format!("a3110000-0000-4000-8000-{index:012x}")
}

/// Panes 1..=count as a right-leaning chain of even vertical splits, as the recorder builds it.
fn chain(count: u64) -> Value {
    let mut node = json!({"kind": "pane", "pane_id": pane_id(count)});
    for index in (1..count).rev() {
        node = json!({
            "kind": "split",
            "axis": "vertical",
            "ratio": 0.5,
            "children": [{"kind": "pane", "pane_id": pane_id(index)}, node],
        });
    }
    node
}

struct Case {
    label: String,
    panes: u64,
    columns: i64,
    rows: Option<i64>,
    arrangement: String,
    expected: Result<Value, (String, String)>,
}

fn cases() -> Vec<Case> {
    let fixture: Value = serde_json::from_str(CASES).expect("arrangement fixture parses");
    let cases = fixture["cases"].as_array().expect("fixture cases");
    assert_eq!(cases.len(), RECORDED_CASES, "fixture case count");
    cases
        .iter()
        .map(|case| {
            let panes = case["panes"].as_u64().expect("panes");
            let columns = case["columns"].as_i64().expect("columns");
            let rows = case["rows"].as_i64();
            let arrangement = case["arrangement"]
                .as_str()
                .expect("arrangement")
                .to_owned();
            let expected = match (case.get("ok"), case.get("err")) {
                (Some(layout), None) => Ok(layout.clone()),
                (None, Some(err)) => Err((
                    err[0].as_str().expect("error code").to_owned(),
                    err[1].as_str().expect("error message").to_owned(),
                )),
                _ => panic!("a case records exactly one of ok and err: {case}"),
            };
            Case {
                label: format!("{panes} panes, {columns}x{rows:?}, {arrangement}"),
                panes,
                columns,
                rows,
                arrangement,
                expected,
            }
        })
        .collect()
}

fn check(case: &Case) {
    let actual = arrange(
        chain(case.panes),
        case.columns,
        case.rows,
        &case.arrangement,
    );
    assert_eq!(actual, case.expected, "{}", case.label);
}

#[test]
fn rebalance_layouts_match_python() {
    let cases = cases();
    let layouts: Vec<&Case> = cases.iter().filter(|case| case.expected.is_ok()).collect();
    assert!(!layouts.is_empty(), "fixture records layouts");
    layouts.into_iter().for_each(check);
}

#[test]
fn rebalance_refusals_match_python_in_argument_order() {
    // Includes an unknown arrangement with an undersized viewport: Python validates the
    // arrangement first, so its message wins over the columns and rows checks.
    let cases = cases();
    let refusals: Vec<&Case> = cases.iter().filter(|case| case.expected.is_err()).collect();
    assert!(!refusals.is_empty(), "fixture records refusals");
    refusals.into_iter().for_each(check);
}
