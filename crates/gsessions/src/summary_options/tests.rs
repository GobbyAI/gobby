use std::path::Path;

use serde_json::json;

use super::*;

fn context() -> HandoffContext {
    HandoffContext {
        active_gobby_task: Some(
            json!({"title": "Port summaries", "id": "t-1", "state": {"is_closed": false}}),
        ),
        active_worktree: Some(
            json!({"branch_name": "feature/x", "worktree_path": "/w/x", "task_id": "t-1"}),
        ),
        git_commits: vec![
            json!({"hash": "0123456789abcdef", "message": "first"}),
            json!({"message": "no hash"}),
        ],
        git_status: " M src/lib.rs\n?? notes_lib.rs\n M docs/a b.md".into(),
        files_modified: vec![
            "/repo/src/lib.rs".into(),
            "/repo/lib.rs".into(),
            "/elsewhere/docs/a b.md".into(),
            "docs/a b.md".into(),
        ],
        initial_goal: "Write the port.".into(),
        recent_activity: (0..7).map(|step| format!("step {step}")).collect(),
        ..HandoffContext::default()
    }
}

/// Recorded from Python's `format_handoff_as_markdown(ctx, cwd=Path("/repo"))`.
#[test]
fn code_only_summary_matches_python() {
    assert_eq!(
        code_summary_markdown(&context(), Path::new("/repo")),
        "### Active Task\n**Port summaries** (t-1)\nState: ready\n\n### Worktree Context\n- \
         **Branch**: `feature/x`\n- **Path**: `/w/x`\n- **Base**: `main`\n- **Task**: t-1\n\n\
         ### Commits This Session\n- `0123456` first\n- no hash\n\n### Uncommitted Changes\n```\n \
         M src/lib.rs\n?? notes_lib.rs\n M docs/a b.md\n```\n\n### Files Being Modified\n- \
         src/lib.rs\n- lib.rs\n- docs/a b.md\n\n### Original Goal\nWrite the port.\n\n### \
         Recent Activity\n- step 0\n- step 1\n- step 2\n- step 3\n- step 4"
    );
    let closed = HandoffContext {
        active_gobby_task: Some(json!({"title": null, "state": "closed"})),
        files_modified: vec!["a".into()],
        initial_goal: "Goal".into(),
        ..HandoffContext::default()
    };
    assert_eq!(
        code_summary_markdown(&closed, Path::new("/repo")),
        "### Active Task\n**None** (unknown)\nState: closed"
    );
}

/// Python's `_append_summary_notes` and the body's field errors.
#[test]
fn notes_and_options_match_the_cli() {
    assert_eq!(
        append_notes("Body\n\n", Some("  note  ")),
        "Body\n\n## Notes\nnote"
    );
    assert_eq!(append_notes("Body\n", Some("   ")), "Body\n");
    assert_eq!(append_notes("Body\n", None), "Body\n");
    assert_eq!(summary_options(Value::Null), Ok(None));
    assert_eq!(
        summary_options(json!({})),
        Ok(Some(SummaryOptions {
            notes: None,
            code_fallback: false,
            persist: true,
        }))
    );
    assert_eq!(
        summary_options(json!({"notes": "n", "fallback": "code", "persist": false})),
        Ok(Some(SummaryOptions {
            notes: Some("n".into()),
            code_fallback: true,
            persist: false,
        }))
    );
    assert_eq!(
        summary_options(json!({"notes": 1, "fallback": "model", "persist": "no"})),
        Err(vec![
            json!({"type": "string_type", "loc": ["body", "notes"],
                "msg": "Input should be a valid string", "input": 1}),
            json!({"type": "literal_error", "loc": ["body", "fallback"],
                "msg": "Input should be 'code'", "input": "model",
                "ctx": {"expected": "'code'"}}),
            json!({"type": "bool_type", "loc": ["body", "persist"],
                "msg": "Input should be a valid boolean", "input": "no"}),
        ])
    );
}

/// The final write follows exactly one snapshot: the generation's for its markdown, even
/// when the joining request read a newer row, and the request's own for the code-only
/// summary built from it. The route cannot pause between the generation's commit and a
/// late joiner's read without a production hook, so the selection is checked here.
#[test]
fn final_guard_never_mixes_snapshots() {
    let generation = "generation snapshot, with the summary time its write stored";
    let request = "joiner's snapshot, read after the generation's commit";
    assert_eq!(
        final_guard(FinalSource::Generated, &generation, &request),
        &generation
    );
    assert_eq!(
        final_guard(FinalSource::CodeOnly, &generation, &request),
        &request
    );
}
