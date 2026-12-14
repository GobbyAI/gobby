//! Pins that a size derived from a write or a trace is held to the same 2 MiB budget as a
//! source read (`condition_helpers_definition_pins.py:362-379`, `_MAX_SOURCE_BYTES`).
//!
//! The projection rows (R1, R2, R3, R5, R6) each build a projected source past `MAX_SOURCE_BYTES`
//! from small inputs and expect the read's TooLarge failure line for that path. The trace row
//! (R4) folds a doubling chain of bindings through `string()` to about 16 MiB and expects a
//! resource refusal. Every source is in memory under a synthetic root; the catalog holds only a
//! synthetic name.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gobby_workflows::condition::helpers::definition_pins::projection::{
    ProjectionFailure, SourceFiles, projected_definition_pins,
};
use gobby_workflows::condition::helpers::definition_pins::{PinRefusal, definition_pins};
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::seams::MAX_SOURCE_BYTES;
use serde_json::{Value, json};

const ROOT: &str = "/synthetic/project";
const TEST_PATH: &str = "tests/test_synthetic.py";
const TOO_LARGE: &str = "tests/test_synthetic.py: target is too large to inspect (maximum 2 MiB); \
                         use a projectable write";

/// Sources served from memory, keyed by absolute path; any other path is missing.
struct Memory(BTreeMap<String, Vec<u8>>);

impl SourceFiles for Memory {
    fn read(&mut self, path: &str, limit: usize) -> Result<Option<Vec<u8>>, ProjectionFailure> {
        Ok(self
            .0
            .get(path)
            .map(|bytes| bytes[..bytes.len().min(limit)].to_vec()))
    }
}

fn names() -> BTreeSet<String> {
    BTreeSet::from(["quartz".to_owned()])
}

/// The projection's failure lines for `tool_input` over the test file holding `source`.
fn project(source: &str, tool_input: Value) -> Option<Vec<String>> {
    let mut files = Memory(BTreeMap::from([(
        format!("{ROOT}/{TEST_PATH}"),
        source.as_bytes().to_vec(),
    )]));
    let tool_input = Native::from_json(&tool_input).expect("tool input converts");
    let event_data = Native::from_json(&json!({})).expect("event data converts");
    projected_definition_pins(&mut files, Some(ROOT), &tool_input, &event_data, || {
        Some(Arc::new(names()))
    })
}

fn too_large() -> Option<Vec<String>> {
    Some(vec![TOO_LARGE.to_owned()])
}

#[test]
fn r1_replace_all_edit_projecting_past_the_budget_is_too_large() {
    // 1,024 one-byte matches, each replaced by 4 KiB: a 4 MiB projection.
    let source = "x".repeat(1024);
    let input = json!({
        "file_path": TEST_PATH,
        "old_string": "x",
        "new_string": "y".repeat(4096),
        "replace_all": true,
    });
    assert_eq!(project(&source, input), too_large());
}

#[test]
fn r2_patch_hunk_adding_past_the_budget_is_too_large() {
    let patch = format!(
        "*** Begin Patch\n*** Update File: {TEST_PATH}\n@@\n x\n+{}\n*** End Patch\n",
        "y".repeat(MAX_SOURCE_BYTES)
    );
    assert_eq!(project("x\n", json!({"patch": patch})), too_large());
}

#[test]
fn r3_content_write_one_byte_past_the_budget_is_too_large() {
    let input = json!({"file_path": TEST_PATH, "content": "x".repeat(MAX_SOURCE_BYTES + 1)});
    assert_eq!(project("x\n", input), too_large());
}

/// `n0` is a 1 KiB literal and each `n{k}` is `n{k-1} + n{k-1}`; `agent = n14` folds the top
/// binding, about 16 MiB, through `string()` as a selection value.
fn doubling_chain() -> String {
    let mut source = format!("n0 = '{}'\n", "x".repeat(1024));
    for level in 1..=14 {
        source.push_str(&format!("n{level} = n{0} + n{0}\n", level - 1));
    }
    source.push_str("agent = n14\n");
    source
}

#[test]
fn r4_trace_folding_past_the_budget_is_a_resource_refusal() {
    assert_eq!(
        definition_pins(&doubling_chain(), &names()),
        Err(PinRefusal::Resource)
    );
}

#[test]
fn r5_edits_past_the_budget_only_together_are_too_large() {
    // Each edit alone projects to about 1.5 MiB; both together to about 3 MiB.
    let half = MAX_SOURCE_BYTES * 3 / 4;
    let input = json!({
        "file_path": TEST_PATH,
        "edits": [
            {"old_string": "a", "new_string": "y".repeat(half)},
            {"old_string": "b", "new_string": "z".repeat(half)},
        ],
    });
    assert_eq!(project("a\nb\n", input), too_large());
}

#[test]
fn r6_edit_past_the_budget_is_too_large_even_when_a_later_edit_shrinks_it() {
    // The first edit projects to 3 MiB; the second folds each 3 KiB run back to one byte. Only a
    // check after each edit sees the first projection.
    let grown = "y".repeat(3072);
    let input = json!({
        "file_path": TEST_PATH,
        "edits": [
            {"old_string": "x", "new_string": grown, "replace_all": true},
            {"old_string": grown, "new_string": "z", "replace_all": true},
        ],
    });
    assert_eq!(project(&"x".repeat(1024), input), too_large());
}
