use std::sync::Arc;

use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{ProxyResult, ScriptedProxy, Seams, subject as lifecycle};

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

fn replay_probe(edited_replacement: bool) -> Arc<Probe> {
    let probe = probe(true, true);
    {
        let mut persisted = probe.persisted.lock().expect("fixture variables");
        if edited_replacement {
            persisted["task_edited_files"][OTHER.to_string()] = json!(["second-fixture.txt"]);
        }
        persisted[COMMITS] = json!(true);
    }
    probe
        .commit_answers
        .lock()
        .expect("fixture answers")
        .insert((PROJECT, TARGET), Ok(true));
    probe
}

async fn replay_target(
    probe: &Arc<Probe>,
    original: Value,
    rewritten: Value,
) -> Result<DriverOutcome, DriverError> {
    let mut rule = note_row();
    rule.definition = Some(json!({
        "event": "before_tool", "mandatory": true,
        "effects": [
            {
                "type": "block",
                "when": "variables.get('target_task_has_edits') and not target_task_has_commits",
                "reason": "Fixture requires a linked commit"
            },
            {"type": "proxy_hook", "handler": "fixture-replay-target"}
        ]
    }));
    let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Changed(
        rewritten
            .as_object()
            .expect("fixture replacement input")
            .clone(),
    )));
    let seams = Seams {
        proxies: proxy.clone(),
        ..Seams::default()
    };
    let driver = subject(vec![rule], Arc::clone(probe), Arc::new(lifecycle(seams)));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.data = original
        .as_object()
        .expect("fixture original input")
        .clone();
    let mut admission = Admission(0);
    let classes = ToolClassPolicy::default();
    let outcome = driver
        .evaluate(DriverInput {
            project: PassProject::Project(PROJECT),
            ..input(
                &mut hook,
                Some(Uuid::from_u128(607)),
                &classes,
                &mut admission,
            )
        })
        .await;
    assert_eq!(proxy.calls().len(), 1, "fixture replay must run");
    let persisted = probe.variables();
    assert_eq!(persisted.get(EDITS), Some(&json!(false)));
    assert_eq!(persisted.get(COMMITS), Some(&json!(true)));
    outcome
}

fn replay_reads(probe: &Probe, expected: &[(Uuid, Uuid)]) {
    assert_eq!(
        probe.commit_reads.lock().expect("fixture reads").as_slice(),
        expected
    );
}

#[tokio::test]
async fn replay_reuses_proof_for_same_canonical_edited_task() {
    let probe = replay_probe(false);
    let outcome = replay_target(
        &probe,
        direct("close_task"),
        json!({"task_id": "#73", "project_id": FOREIGN}),
    )
    .await
    .expect("fixture verdict");
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    replay_reads(&probe, &[(PROJECT, TARGET)]);
}

#[tokio::test]
async fn replay_reads_its_own_linked_commit_for_changed_edited_task() {
    let probe = replay_probe(true);
    probe
        .commit_answers
        .lock()
        .expect("fixture answers")
        .insert((PROJECT, OTHER), Ok(true));
    let outcome = replay_target(
        &probe,
        direct("close_task"),
        json!({"task_id": OTHER, "project_id": FOREIGN}),
    )
    .await
    .expect("fixture verdict");
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    replay_reads(&probe, &[(PROJECT, TARGET), (PROJECT, OTHER)]);
}

#[tokio::test]
async fn replay_requires_independent_proof_for_changed_edited_task() {
    for row in [Some((PROJECT, false)), None, Some((FOREIGN, true))] {
        let probe = replay_probe(true);
        if let Some((project, linked)) = row {
            probe
                .commit_answers
                .lock()
                .expect("fixture answers")
                .insert((project, OTHER), Ok(linked));
        }
        let outcome = replay_target(
            &probe,
            direct("close_task"),
            json!({"task_id": OTHER, "project_id": FOREIGN}),
        )
        .await
        .expect("fixture verdict");
        assert_eq!(outcome.response.decision, HookDecision::Block, "{row:?}");
        replay_reads(&probe, &[(PROJECT, TARGET), (PROJECT, OTHER)]);
    }
}

#[tokio::test]
async fn replay_of_changed_unedited_task_does_not_read_again() {
    let probe = replay_probe(false);
    let outcome = replay_target(
        &probe,
        direct("close_task"),
        json!({"task_id": OTHER, "project_id": FOREIGN}),
    )
    .await
    .expect("fixture verdict");
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    replay_reads(&probe, &[(PROJECT, TARGET)]);
}

#[tokio::test]
async fn replay_keeps_changed_target_read_error_typed() {
    let probe = replay_probe(true);
    probe
        .commit_answers
        .lock()
        .expect("fixture answers")
        .insert((PROJECT, OTHER), Err(DriverError::SeamUnavailable));
    let outcome = replay_target(
        &probe,
        direct("close_task"),
        json!({"task_id": OTHER, "project_id": FOREIGN}),
    )
    .await;
    assert_eq!(outcome.err(), Some(DriverError::SeamUnavailable));
    replay_reads(&probe, &[(PROJECT, TARGET), (PROJECT, OTHER)]);
}

#[tokio::test]
async fn replay_with_competing_wrapper_arguments_keeps_gate() {
    let probe = replay_probe(true);
    let original = json!({
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-tasks",
            "tool_name": "close_task",
            "arguments": {"task_id": TARGET},
        }
    });
    let rewritten = json!({
        "server_name": "gobby-tasks",
        "tool_name": "close_task",
        "arguments": {"task_id": TARGET},
        "args": {"task_id": OTHER, "project_id": FOREIGN},
    });
    let outcome = replay_target(&probe, original, rewritten)
        .await
        .expect("fixture verdict");
    assert_eq!(outcome.response.decision, HookDecision::Block);
    replay_reads(&probe, &[(PROJECT, TARGET)]);
}

#[tokio::test]
async fn replay_with_missing_disagreed_or_ineligible_wrapper_target_does_not_read_or_reuse() {
    let original = json!({
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-tasks",
            "tool_name": "close_task",
            "arguments": {"task_id": TARGET},
        }
    });
    for tool in [None, Some("de_escalate_task"), Some("get_task")] {
        let probe = replay_probe(false);
        let mut rewritten = json!({
            "server_name": "gobby-tasks", "arguments": {"task_id": TARGET}
        });
        if let Some(tool) = tool {
            rewritten["tool_name"] = json!(tool);
        }
        let outcome = replay_target(&probe, original.clone(), rewritten)
            .await
            .expect("fixture verdict");
        assert_eq!(outcome.response.decision, HookDecision::Block, "{tool:?}");
        replay_reads(&probe, &[(PROJECT, TARGET)]);
    }
}
