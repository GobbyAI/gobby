//! Hook adapter exports used from outside the crate (plan section A2b, items 4 and 5).

use anyhow::{Context, Result};
use gobby_sessions::execution_chain::literal_shell_calls::literal_exec_calls;
use gobby_sessions::execution_chain::native_exec_failures::is_simple_native_exec_cell;
use gobby_sessions::transcripts::parser::observed_reasoning_effort;
use serde_json::Value;

// Python literal_shell_calls.py:29, native_exec_failures.py:22 and
// sessions/reasoning_effort.py:28, captured with uv run --no-sync.
// Receipt SHA-256: eb698ea8752fe31f595fc5517647de7d240c35f52f5f4d8987cc4ef16bc6b0b5.
// Oracle SHA-256: 7829161e7ad54bed9fd639e867cadd0559efc8f5947a9930847492a8aaa3c420.
const RECEIPT: &str = include_str!("support/hook_adapter_visibility_receipt.json");

fn cases(group: &str) -> Result<Vec<Value>> {
    let receipt: Value = serde_json::from_str(RECEIPT)?;
    receipt[group]
        .as_array()
        .cloned()
        .with_context(|| format!("receipt group {group}"))
}

fn name(case: &Value) -> Result<String> {
    case["name"]
        .as_str()
        .map(str::to_owned)
        .context("case name")
}

#[test]
fn literal_exec_calls_match_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in cases("literal_exec_calls")? {
        let source = case["arguments"].as_str().context("string arguments")?;
        actual.push((
            name(&case)?,
            serde_json::to_value(literal_exec_calls(source))?,
        ));
        expected.push((name(&case)?, case["expected"].clone()));
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn simple_native_exec_cells_match_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in cases("is_simple_native_exec_cell")? {
        actual.push((name(&case)?, is_simple_native_exec_cell(&case["arguments"])));
        expected.push((name(&case)?, case["expected"].as_bool().context("bool")?));
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn observed_reasoning_effort_matches_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in cases("observed_reasoning_effort")? {
        let raw = case["arguments"].as_object().context("object arguments")?;
        actual.push((name(&case)?, observed_reasoning_effort(raw)));
        expected.push((name(&case)?, case["expected"].as_str().map(str::to_owned)));
    }
    assert_eq!(actual, expected);
    Ok(())
}
