//! The two ledger dirty facts (hooks.py:716-745) through the real driver and lifecycle: an
//! admitted delivery that lends trusted ownership reads answers them from the flat post-observer
//! ledgers; any other delivery leaves them unknown. Non-blocking witnesses tell a known answer
//! from an unknown one, since a block rule fails closed on an unknown name.

use std::sync::Arc;

use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{
    DeliveryOwnership, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{ProxyResult, ScriptedProxy, Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;

const DIRTY: &str = "has_dirty_files";
const TARGET_DIRTY: &str = "has_target_task_dirty_files";
const DIRTY_SEEN: &str = "fixture_dirty_seen";
const TARGET_SEEN: &str = "fixture_target_dirty_seen";
const GATE_REASON: &str = "Fixture gate saw dirty files";
const ROOT: &str = "/fixture/checkout";
const ELSEWHERE: &str = "/fixture/other-checkout";
const SESSION: Uuid = Uuid::from_u128(0x0d1_0001);
const PROJECT: Uuid = Uuid::from_u128(0x0d1_0002);
const CLEAN_TASK: Uuid = Uuid::from_u128(0x0d1_0003);
const DIRTY_TASK: Uuid = Uuid::from_u128(0x0d1_0004);

/// What one delivery admits: its session, project and lent checkout path.
#[derive(Clone, Copy)]
struct Admitted {
    session: Option<Uuid>,
    project: PassProject,
    project_path: Option<&'static str>,
}

const ADMITTED: Admitted = Admitted {
    session: Some(SESSION),
    project: PassProject::Project(PROJECT),
    project_path: Some(ROOT),
};

fn row(id: u128, trigger: &str, body: Value) -> StoredRule {
    let mut definition = json!({"event": trigger, "mandatory": true});
    definition
        .as_object_mut()
        .expect("fixture definition")
        .extend(body.as_object().expect("fixture body").clone());
    StoredRule {
        id: Uuid::from_u128(id),
        name: format!("fixture-dirty-{id}"),
        priority: i32::try_from(id).expect("small fixture priority"),
        definition: Some(definition),
        ..note_row()
    }
}

/// For each fact, one rule that records "dirty" when it holds and one that records "clear" when
/// it does not. An unknown name fires neither, because neither rule blocks.
fn witnesses(trigger: &str) -> Vec<StoredRule> {
    let mut rows = Vec::new();
    for (index, (fact, seen)) in [(DIRTY, DIRTY_SEEN), (TARGET_DIRTY, TARGET_SEEN)]
        .into_iter()
        .enumerate()
    {
        for (offset, (when, value)) in
            [(fact.to_owned(), "dirty"), (format!("not {fact}"), "clear")]
                .into_iter()
                .enumerate()
        {
            let id = 10 + 2 * index + offset;
            rows.push(row(
                u128::try_from(id).expect("small fixture id"),
                trigger,
                json!({
                    "when": when,
                    "effects": [{"type": "set_variable", "variable": seen, "value": value}],
                }),
            ));
        }
    }
    rows
}

fn gate(trigger: &str, when: &str) -> StoredRule {
    row(
        30,
        trigger,
        json!({"when": when, "effects": [{"type": "block", "reason": GATE_REASON}]}),
    )
}

fn trigger(kind: HookEventType) -> &'static str {
    match kind {
        HookEventType::Stop => "turn_end",
        HookEventType::BeforeTool => "before_tool",
        HookEventType::AfterTool => "after_tool",
        _ => unreachable!("unsupported fixture event"),
    }
}

async fn deliver(
    kind: HookEventType,
    data: Value,
    stored: Value,
    admitted: Admitted,
    rows: Vec<StoredRule>,
    seams: Seams,
) -> DriverOutcome {
    let probe = Arc::new(Probe::default());
    *probe.persisted.lock().expect("fixture variables") =
        stored.as_object().expect("fixture variables").clone();
    let driver = subject(rows, probe, Arc::new(lifecycle(seams)));
    let reads = fixture_fact_reads(None, false);
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    hook.data = data.as_object().expect("fixture event data").clone();
    let classes = ToolClassPolicy::default();
    let mut admission = Admission::default();
    let outcome = driver
        .evaluate(DriverInput {
            project: admitted.project,
            ownership: admitted.project_path.map(|path| DeliveryOwnership {
                reads: &reads,
                project_path: path.into(),
            }),
            ..input(&mut hook, admitted.session, &classes, &mut admission)
        })
        .await
        .expect("complete the fixture delivery");
    assert_eq!(admission.0, 1, "the driver releases the admission slot");
    outcome
}

/// The witnessed answers: Some("dirty"), Some("clear"), or None for an unknown fact.
fn seen(outcome: &DriverOutcome) -> (Option<&str>, Option<&str>) {
    let read = |name| outcome.eager_changes.get(name).and_then(Value::as_str);
    (read(DIRTY_SEEN), read(TARGET_SEEN))
}

async fn witnessed(
    kind: HookEventType,
    data: Value,
    stored: Value,
    admitted: Admitted,
) -> DriverOutcome {
    deliver(
        kind,
        data,
        stored,
        admitted,
        witnesses(trigger(kind)),
        Seams::default(),
    )
    .await
}

fn clear_ledger() -> Value {
    json!({
        "session_dirty_files": [],
        "session_dirty_file_checkouts": {},
        "task_edited_files": {(CLEAN_TASK.to_string()): []},
    })
}

fn dirty_ledger() -> Value {
    json!({
        "session_dirty_files": ["src/dirty.rs"],
        "session_dirty_file_checkouts": {(ROOT): ["src/dirty.rs"]},
        "task_edited_files": {
            (CLEAN_TASK.to_string()): [],
            (DIRTY_TASK.to_string()): ["src/dirty.rs"],
        },
    })
}

fn task_call(tool: &str, task: Uuid) -> Value {
    json!({
        "tool_name": format!("mcp__gobby-tasks__{tool}"),
        "tool_input": {"task_id": task.to_string()},
    })
}

fn bash(command: &str) -> Value {
    json!({"tool_name": "Bash", "tool_input": {"command": command}})
}

/// hooks.py:739-745 on an admitted, proved-clear checkout: both facts are known false, so the
/// clear witnesses fire and a gate on the dirty fact stays open.
#[tokio::test]
async fn admitted_clear_checkout_answers_dirty_facts_false() {
    let mut rows = witnesses("turn_end");
    rows.push(gate("turn_end", DIRTY));
    let outcome = deliver(
        HookEventType::Stop,
        json!({}),
        clear_ledger(),
        ADMITTED,
        rows,
        Seams::default(),
    )
    .await;
    assert_eq!(
        seen(&outcome),
        (Some("clear"), Some("clear")),
        "a proved-clear admitted checkout must answer both dirty facts false"
    );
    assert_eq!(outcome.response.decision, HookDecision::Allow);
}

/// A dirty ledger answers true, and the gate on it blocks with its own reason.
#[tokio::test]
async fn admitted_dirty_ledger_answers_dirty() {
    let mut rows = witnesses("turn_end");
    rows.push(gate("turn_end", DIRTY));
    let outcome = deliver(
        HookEventType::Stop,
        json!({}),
        dirty_ledger(),
        ADMITTED,
        rows,
        Seams::default(),
    )
    .await;
    // Stop selects no target task, so its target fact is clear.
    assert_eq!(seen(&outcome), (Some("dirty"), Some("clear")));
    assert_eq!(outcome.response.decision, HookDecision::Block);
}

/// The flat ledger keeps Python's cross-checkout meaning: a path recorded only under another
/// checkout is still this session's dirty file.
#[tokio::test]
async fn path_recorded_under_another_checkout_stays_dirty() {
    let stored = json!({
        "session_dirty_files": ["src/elsewhere.rs"],
        "session_dirty_file_checkouts": {(ELSEWHERE): ["src/elsewhere.rs"]},
    });
    let outcome = witnessed(HookEventType::Stop, json!({}), stored, ADMITTED).await;
    assert_eq!(seen(&outcome), (Some("dirty"), Some("clear")));
}

/// No lent reads, no session, no admitted project or an empty checkout path: nothing anchors the
/// ledger, so both names stay unknown and a gate on either fails closed.
#[tokio::test]
async fn unanchored_deliveries_leave_dirty_facts_unknown() {
    for (label, admitted) in [
        (
            "no reads",
            Admitted {
                project_path: None,
                ..ADMITTED
            },
        ),
        (
            "no session",
            Admitted {
                session: None,
                ..ADMITTED
            },
        ),
        (
            "global only",
            Admitted {
                project: PassProject::GlobalOnly,
                ..ADMITTED
            },
        ),
        (
            "empty path",
            Admitted {
                project_path: Some(""),
                ..ADMITTED
            },
        ),
    ] {
        let mut rows = witnesses("turn_end");
        rows.push(gate("turn_end", DIRTY));
        let outcome = deliver(
            HookEventType::Stop,
            json!({}),
            clear_ledger(),
            admitted,
            rows,
            Seams::default(),
        )
        .await;
        assert_eq!(seen(&outcome), (None, None), "{label}");
        assert_eq!(outcome.response.decision, HookDecision::Block, "{label}");
    }
}

/// A stored variable under a fact name never answers for it: the ledger does.
#[tokio::test]
async fn protected_dirty_facts_override_stale_stored_values() {
    let mut stale_dirty = clear_ledger();
    stale_dirty[DIRTY] = json!(true);
    stale_dirty[TARGET_DIRTY] = json!(true);
    let outcome = witnessed(HookEventType::Stop, json!({}), stale_dirty, ADMITTED).await;
    assert_eq!(seen(&outcome), (Some("clear"), Some("clear")));

    let mut stale_clear = dirty_ledger();
    stale_clear[DIRTY] = json!(false);
    stale_clear[TARGET_DIRTY] = json!(false);
    let outcome = witnessed(
        HookEventType::BeforeTool,
        task_call("get_task", DIRTY_TASK),
        stale_clear,
        ADMITTED,
    )
    .await;
    assert_eq!(seen(&outcome), (Some("dirty"), Some("dirty")));
}

/// The target fact reads the task the call selects (task_claim_state.py:342); an unverifiable
/// wrapped target leaves it unknown while the session fact stays known.
#[tokio::test]
async fn target_dirty_fact_follows_the_selected_task() {
    for (task, expected) in [(DIRTY_TASK, "dirty"), (CLEAN_TASK, "clear")] {
        let outcome = witnessed(
            HookEventType::BeforeTool,
            task_call("get_task", task),
            dirty_ledger(),
            ADMITTED,
        )
        .await;
        assert_eq!(seen(&outcome), (Some("dirty"), Some(expected)), "{task}");
    }
    // A wrapped task lifecycle call without a task ref selects no verifiable target.
    let unverified = json!({
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-tasks",
            "tool_name": "de_escalate_task",
            "arguments": {},
        },
    });
    let outcome = witnessed(
        HookEventType::BeforeTool,
        unverified,
        dirty_ledger(),
        ADMITTED,
    )
    .await;
    assert_eq!(seen(&outcome), (Some("dirty"), None));
}

/// hooks.py:517-521: close_task verifies its own paths, so its before-tool pass sees both facts
/// false whatever the ledger holds.
#[tokio::test]
async fn close_task_before_tool_answers_dirty_facts_false() {
    let outcome = witnessed(
        HookEventType::BeforeTool,
        task_call("close_task", DIRTY_TASK),
        dirty_ledger(),
        ADMITTED,
    )
    .await;
    assert_eq!(seen(&outcome), (Some("clear"), Some("clear")));
}

/// hooks.py:716-737 releases clean ledger paths after git activity before these facts, and no
/// native reconcile exists yet: such an after-tool event leaves both names unknown. Any other
/// after-tool event answers from the ledger.
#[tokio::test]
async fn after_tool_git_activity_leaves_dirty_facts_unknown() {
    let link = json!({
        "tool_name": "mcp__gobby__call_tool",
        "mcp_server": "gobby-tasks",
        "mcp_tool": "link_commit",
        "tool_input": {
            "server_name": "gobby-tasks",
            "tool_name": "link_commit",
            "arguments": {"task_id": DIRTY_TASK.to_string(), "commit_sha": "abc1234"},
        },
    });
    for (label, data) in [
        ("git status", bash("git status --short")),
        ("chained git", bash("cd src && git commit -m fixture")),
        ("commit link", link),
    ] {
        let outcome = witnessed(HookEventType::AfterTool, data, dirty_ledger(), ADMITTED).await;
        assert_eq!(seen(&outcome), (None, None), "{label}");
    }
    for (label, data) in [
        ("plain shell", bash("ls src")),
        ("git inside a word", bash("echo digit")),
        (
            "edit",
            json!({"tool_name": "Edit", "tool_input": {"file_path": "src/dirty.rs"}}),
        ),
    ] {
        let outcome = witnessed(HookEventType::AfterTool, data, dirty_ledger(), ADMITTED).await;
        assert_eq!(seen(&outcome), (Some("dirty"), Some("clear")), "{label}");
    }
}

/// core.py:783-788: the block-only replay of a rewritten call recalculates the target fact for
/// the task the rewritten input selects, in both directions.
#[tokio::test]
async fn rewrite_replay_recalculates_the_target_dirty_fact() {
    for (when, original, rewritten) in [
        (TARGET_DIRTY.to_owned(), CLEAN_TASK, DIRTY_TASK),
        (format!("not {TARGET_DIRTY}"), DIRTY_TASK, CLEAN_TASK),
    ] {
        let rule = row(
            40,
            "before_tool",
            json!({
                "effects": [
                    {"type": "block", "when": when, "reason": GATE_REASON},
                    {"type": "proxy_hook", "handler": "fixture-dirty-target"},
                ],
            }),
        );
        let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Changed(
            json!({"task_id": rewritten.to_string()})
                .as_object()
                .expect("fixture replacement input")
                .clone(),
        )));
        let outcome = deliver(
            HookEventType::BeforeTool,
            task_call("get_task", original),
            dirty_ledger(),
            ADMITTED,
            vec![rule],
            Seams {
                proxies: proxy.clone(),
                ..Seams::default()
            },
        )
        .await;
        assert_eq!(
            proxy.calls().len(),
            1,
            "{when}: the first pass must see a known target and reach the replay"
        );
        assert_eq!(outcome.response.decision, HookDecision::Block, "{when}");
        assert!(
            outcome
                .response
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains(GATE_REASON)),
            "{when}"
        );
    }
}
