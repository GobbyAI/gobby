use std::sync::Arc;

use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};

const PROJECT: Uuid = Uuid::from_u128(601);
const FOREIGN: Uuid = Uuid::from_u128(602);
const TARGET: Uuid = Uuid::from_u128(603);
const OTHER: Uuid = Uuid::from_u128(604);
const EDITS: &str = "target_task_has_edits";
const COMMITS: &str = "target_task_has_commits";
const WITNESS: &str = "fixture_target_reads_agree";

fn probe(edited: bool, commits: bool) -> Arc<Probe> {
    let probe = Arc::new(Probe::default());
    let edited_target = if edited { TARGET } else { OTHER };
    *probe.persisted.lock().expect("fixture variables") = json!({
        "claimed_tasks": {(TARGET.to_string()): "#73"},
        "task_edited_files": {(edited_target.to_string()): ["fixture.txt"]},
        (EDITS): !edited,
        (COMMITS): !commits
    })
    .as_object()
    .expect("fixture variables")
    .clone();
    probe
}

fn direct(tool: &str) -> Value {
    json!({
        "tool_name": format!("mcp__gobby-tasks__{tool}"),
        "tool_input": {"task_id": TARGET, "project_id": FOREIGN},
    })
}

async fn deliver(
    probe: &Arc<Probe>,
    kind: HookEventType,
    data: Value,
    project: PassProject,
    expected: (bool, bool),
) -> Result<DriverOutcome, DriverError> {
    let (edited, commits) = expected;
    let when = [(EDITS, edited), (COMMITS, commits)]
        .into_iter()
        .flat_map(|(name, expected)| {
            let literal = if expected { "True" } else { "False" };
            [
                format!("{name} == {literal}"),
                format!("variables.get('{name}') == {literal}"),
            ]
        })
        .collect::<Vec<_>>()
        .join(" and ");
    let trigger = match kind {
        HookEventType::BeforeTool => "before_tool",
        HookEventType::AfterTool => "after_tool",
        _ => unreachable!("unsupported fixture delivery"),
    };
    let mut witness = note_row();
    witness.definition = Some(json!({
        "event": trigger, "mandatory": true, "when": when,
        "effects": [{"type": "set_variable", "variable": WITNESS, "value": true}],
    }));
    let mut gate = note_row();
    gate.id = Uuid::from_u128(605);
    gate.name = "fixture-requires-commit".into();
    gate.priority = 20;
    gate.definition = Some(json!({
        "event": trigger, "mandatory": true,
        "when": "target_task_has_edits and not target_task_has_commits",
        "effects": [{"type": "block", "reason": "Fixture requires a linked commit"}],
    }));
    let driver = subject(
        vec![witness, gate],
        Arc::clone(probe),
        Arc::new(lifecycle(Seams::default())),
    );
    let mut hook = event(SessionSource::Codex);
    hook.event_type = kind;
    hook.project_id = Some(FOREIGN.to_string());
    hook.data = data.as_object().expect("fixture tool input").clone();
    let mut admission = Admission(0);
    let classes = ToolClassPolicy::default();
    let outcome = driver
        .evaluate(DriverInput {
            project,
            ..input(
                &mut hook,
                Some(Uuid::from_u128(606)),
                &classes,
                &mut admission,
            )
        })
        .await;
    let persisted = probe.variables();
    assert_eq!(persisted.get(EDITS), Some(&json!(!edited)));
    assert_eq!(persisted.get(COMMITS), Some(&json!(!commits)));
    outcome
}

fn decision(outcome: DriverOutcome, expected: HookDecision) {
    assert_eq!(outcome.response.decision, expected);
    assert_eq!(outcome.eager_changes.get(WITNESS), Some(&json!(true)));
    assert!(!outcome.eager_changes.contains_key(EDITS));
    assert!(!outcome.eager_changes.contains_key(COMMITS));
}

#[tokio::test]
async fn linked_commit_opens_both_edited_task_deliveries() {
    let proxy = json!({
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-tasks", "tool_name": "de_escalate_task",
            "arguments": {"task_id": 73, "project_id": FOREIGN},
        },
    });
    for data in [direct("close_task"), proxy] {
        let probe = probe(true, true);
        probe
            .commit_answers
            .lock()
            .expect("fixture answers")
            .insert((PROJECT, TARGET), Ok(true));
        let outcome = deliver(
            &probe,
            HookEventType::BeforeTool,
            data,
            PassProject::Project(PROJECT),
            (true, true),
        )
        .await
        .expect("fixture verdict");
        decision(outcome, HookDecision::Allow);
        assert_eq!(
            *probe.commit_reads.lock().expect("fixture reads"),
            [(PROJECT, TARGET)]
        );
    }
}

#[tokio::test]
async fn unlinked_missing_and_foreign_tasks_keep_the_gate() {
    for row in [Some((PROJECT, false)), None, Some((FOREIGN, true))] {
        let probe = probe(true, false);
        if let Some((project, linked)) = row {
            probe
                .commit_answers
                .lock()
                .expect("fixture answers")
                .insert((project, TARGET), Ok(linked));
        }
        let outcome = deliver(
            &probe,
            HookEventType::BeforeTool,
            direct("close_task"),
            PassProject::Project(PROJECT),
            (true, false),
        )
        .await
        .expect("fixture verdict");
        assert_eq!(
            *probe.commit_reads.lock().expect("fixture reads"),
            [(PROJECT, TARGET)],
            "{row:?}"
        );
        decision(outcome, HookDecision::Block);
    }
}

#[tokio::test]
async fn malformed_ledger_key_does_not_shadow_claimed_alias() {
    let probe = probe(true, false);
    probe.persisted.lock().expect("fixture variables")["task_edited_files"]["#73"] =
        json!("not a file list");
    let outcome = deliver(
        &probe,
        HookEventType::BeforeTool,
        json!({
            "tool_name": "mcp__gobby-tasks__close_task",
            "tool_input": {"task_id": "#73"},
        }),
        PassProject::Project(PROJECT),
        (true, false),
    )
    .await
    .expect("fixture verdict");
    decision(outcome, HookDecision::Block);
    assert_eq!(
        *probe.commit_reads.lock().expect("fixture reads"),
        [(PROJECT, TARGET)]
    );
}

#[tokio::test]
async fn linked_commit_read_failure_stays_typed() {
    let probe = probe(true, false);
    probe
        .commit_answers
        .lock()
        .expect("fixture answers")
        .insert((PROJECT, TARGET), Err(DriverError::SeamUnavailable));
    let outcome = deliver(
        &probe,
        HookEventType::BeforeTool,
        direct("close_task"),
        PassProject::Project(PROJECT),
        (true, false),
    )
    .await;
    assert_eq!(outcome.err(), Some(DriverError::SeamUnavailable));
    assert_eq!(
        *probe.commit_reads.lock().expect("fixture reads"),
        [(PROJECT, TARGET)]
    );
}

#[tokio::test]
async fn commit_reads_require_before_tool_task_lifecycle_edit_and_project() {
    use HookEventType::{AfterTool, BeforeTool};

    for (kind, tool, project, edited) in [
        (AfterTool, "close_task", PassProject::Project(PROJECT), true),
        (BeforeTool, "get_task", PassProject::Project(PROJECT), true),
        (
            BeforeTool,
            "close_task",
            PassProject::Project(PROJECT),
            false,
        ),
        (BeforeTool, "close_task", PassProject::GlobalOnly, true),
    ] {
        let probe = probe(edited, false);
        probe
            .commit_answers
            .lock()
            .expect("fixture answers")
            .insert((PROJECT, TARGET), Ok(true));
        let outcome = deliver(&probe, kind, direct(tool), project, (edited, false))
            .await
            .expect("fixture verdict");
        assert!(
            probe.commit_reads.lock().expect("fixture reads").is_empty(),
            "{kind:?} {tool} {project:?}"
        );
        decision(
            outcome,
            if edited {
                HookDecision::Block
            } else {
                HookDecision::Allow
            },
        );
    }
}
