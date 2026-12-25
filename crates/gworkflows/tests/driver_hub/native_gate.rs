//! Native rule passes under the readers production lends: a taskless repository write meets a
//! synthetic task gate, and helpers that read the resolved project path or the delivery cwd
//! answer as the Python engine does instead of failing closed.

use std::path::Path;
use std::sync::Arc;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::condition::rule_queries::{QueryFuture, TaskQueries, TaskRecord};
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver, StopAnalysisHost,
};
use gobby_workflows::engine::native_driver::CheckoutRoots;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{
    Admission, BlockAuditRow, ClaimMerge, DriverStore, Probe, ProbeStore, event, input, note_row,
    subject, subject_with_store,
};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::{WaitFixture, fixture_wait_reads};

const SESSION: Uuid = Uuid::from_u128(1901);
const PROJECT: Uuid = Uuid::from_u128(1902);
const GATE_REASON: &str = "Fixture task gate: claim a task before this write";

/// The probe store, with the fixture checkout registered as every project's primary root.
struct CheckoutStore {
    probe: ProbeStore,
    root: String,
}

impl DriverStore for CheckoutStore {
    fn checkout_roots<'a>(
        &'a self,
        _origin: EpochScope,
        _project_id: Uuid,
        _overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        let primary = Some(self.root.clone());
        Box::pin(async move {
            Ok(CheckoutRoots {
                primary,
                overlay: None,
            })
        })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.probe.load(session_id)
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        self.probe.merge(session_id, changes, claims)
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.probe.audit(session_id, step, tool_name, rows)
    }
}

fn rule(id: u128, name: &str, definition: Value) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        name: name.into(),
        definition: Some(definition),
        ..note_row()
    }
}

/// A synthetic before-tool gate of the same shape as a task-before-edit rule: the session asks
/// for a task, holds no claim, and writes a repository path that requires one.
fn task_gate() -> StoredRule {
    rule(
        1911,
        "fixture-task-gate",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "variables.get('fixture_requires_task') \
                     and not variables.get('task_claimed') \
                     and event.data.get('canonical_repo_mutation') \
                     and requires_task_for_any_touched_file(\
                         tool_input, source, variables.get('plan_mode'), event.data)",
            "effects": [{"type": "block", "reason": GATE_REASON}],
        }),
    )
}

/// One before-tool delivery of a synthetic rule set: the checkout row, delivery cwd, tool call
/// and stored session variables it runs over.
struct ToolCall<'a> {
    rules: Vec<StoredRule>,
    root: &'a Path,
    cwd: &'a Path,
    tool_name: &'a str,
    tool_input: Value,
    variables: Value,
}

/// Deliver `call` with the provider's cwd and the metadata project path the hook carries.
async fn deliver(call: ToolCall<'_>) -> DriverOutcome {
    let probe = Arc::new(Probe::default());
    if let Some(variables) = call.variables.as_object() {
        probe
            .persisted
            .lock()
            .expect("fixture variables")
            .extend(variables.clone());
    }
    let root_text = call.root.to_string_lossy().into_owned();
    let cwd_text = call.cwd.to_string_lossy().into_owned();
    let driver = subject_with_store(
        call.rules,
        probe.clone(),
        Arc::new(lifecycle(Seams::default())),
        CheckoutStore {
            probe: ProbeStore(probe),
            root: root_text,
        },
    );
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.cwd = Some(cwd_text.clone());
    hook.data = Map::from_iter([
        ("tool_name".to_owned(), json!(call.tool_name)),
        ("tool_input".to_owned(), call.tool_input),
        ("cwd".to_owned(), json!(cwd_text)),
    ]);
    hook.metadata.insert("project_path".into(), json!(cwd_text));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project: PassProject::Project(PROJECT),
        ..input(&mut hook, Some(SESSION), &classes, &mut admission)
    };
    driver
        .evaluate(input)
        .await
        .expect("complete the admitted fixture delivery")
}

/// A taskless Write of `file_path` from `cwd`, gated by [`task_gate`].
async fn deliver_write(root: &Path, cwd: &Path, file_path: &Path) -> DriverOutcome {
    deliver(ToolCall {
        rules: vec![task_gate()],
        root,
        cwd,
        tool_name: "Write",
        tool_input: json!({
            "file_path": file_path.to_string_lossy(),
            "content": "print('fixture')\n",
        }),
        variables: json!({"fixture_requires_task": true, "task_claimed": false}),
    })
    .await
}

fn fixture_checkout() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("create the fixture checkout");
    std::fs::create_dir_all(root.path().join(".gobby")).expect("create .gobby");
    std::fs::write(root.path().join(".gobby/project.json"), "{}").expect("write project.json");
    std::fs::create_dir_all(root.path().join("src")).expect("create src");
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .status()
        .expect("run git init");
    assert!(status.success(), "git init the fixture checkout");
    root
}

fn canonical(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().canonicalize().expect("canonical fixture folder")
}

fn assert_rendered(outcome: &DriverOutcome) {
    let reason = outcome.response.reason.as_deref().unwrap_or_default();
    assert!(
        !reason.contains("{{") && !reason.contains("{%"),
        "no raw template source reaches the response: {reason:?}",
    );
}

/// Criterion 1. Python blocks this write (hooks.py:740-800 with the task-requirement helper):
/// the gate's condition is true, so the block is the rule's own and not a fail-closed one.
#[tokio::test]
async fn a_taskless_repo_source_write_is_blocked_by_the_task_gate() {
    let checkout = fixture_checkout();
    let root = canonical(&checkout);
    let outcome = deliver_write(&root, &root, &root.join("src/fixture_new.py")).await;
    assert_eq!(
        outcome.response.decision,
        HookDecision::Block,
        "a taskless write of a new repo source file is blocked; reason {:?}",
        outcome.response.reason,
    );
    assert!(
        outcome
            .response
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains(GATE_REASON)),
        "the gate's own reason reaches the response: {:?}",
        outcome.response.reason,
    );
}

/// A rule that blocks on, and names, each task-edited file at or over the line ceiling.
fn monolith_rule() -> StoredRule {
    rule(
        1921,
        "fixture-monolith-gate",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "outstanding_monolith_paths()",
            "effects": [{
                "type": "block",
                "reason": "Over the ceiling: {{ outstanding_monolith_paths() | join(', ') }}",
            }],
        }),
    )
}

/// Python reads the project path from the delivery's project context
/// (safe_evaluator.py:696-728), so a task-edited file of 1,000 lines is listed and blocks. The
/// native pass must read the path the driver resolved from the checkout row.
#[tokio::test]
async fn the_monolith_helper_reads_the_resolved_project_path() {
    let checkout = fixture_checkout();
    let root = canonical(&checkout);
    std::fs::write(root.join("src/fixture_big.py"), "x = 1\n".repeat(1_000))
        .expect("write the over-ceiling source");
    let outcome = deliver(ToolCall {
        rules: vec![monolith_rule()],
        root: &root,
        cwd: &root,
        tool_name: "Read",
        tool_input: json!({"file_path": root.join("src/fixture_big.py").to_string_lossy()}),
        variables: json!({"task_edited_files": {"fixture-task": ["src/fixture_big.py"]}}),
    })
    .await;
    assert_eq!(
        outcome.response.decision,
        HookDecision::Block,
        "the over-ceiling task-edited file blocks; reason {:?}",
        outcome.response.reason,
    );
    assert_eq!(
        outcome.response.reason.as_deref(),
        Some(
            "Rule enforced by Gobby: [fixture-monolith-gate]\nOver the ceiling: src/fixture_big.py"
        ),
    );
}

/// A rule that blocks on, and names, each definition pin a write would leave stale.
fn definition_pins_rule() -> StoredRule {
    rule(
        1931,
        "fixture-definition-pins-gate",
        json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "projected_definition_pins(tool_input, event.data)",
            "effects": [{
                "type": "block",
                "reason": "Stale pins: \
                    {{ projected_definition_pins(tool_input, event.data) | join(', ') }}",
            }],
        }),
    )
}

/// The S9 case. Python answers `[]` for a shell call without a structured payload before it
/// looks for any checkout (condition_helpers_definition_pins.py:442-459), so a literal touch
/// from a seat's own folder outside the checkout is allowed and nothing renders raw.
#[tokio::test]
async fn a_shell_touch_from_a_foreign_cwd_is_not_refused_by_definition_pins() {
    let checkout = fixture_checkout();
    let root = canonical(&checkout);
    let workspace = tempfile::tempdir().expect("create the seat folder");
    let workspace = canonical(&workspace);
    let target = workspace.join("fixture-note.md");
    let outcome = deliver(ToolCall {
        rules: vec![definition_pins_rule()],
        root: &root,
        cwd: &workspace,
        tool_name: "Bash",
        tool_input: json!({"command": format!("touch {}", target.to_string_lossy())}),
        variables: json!({}),
    })
    .await;
    assert_rendered(&outcome);
    assert_eq!(
        outcome.response.decision,
        HookDecision::Allow,
        "a shell touch projects no definition pins; reason {:?}",
        outcome.response.reason,
    );
}

/// The task rows a turn end reads: `#1` is open, `#2` is closed, and nothing else exists.
struct FixtureTasks;

impl TaskQueries for FixtureTasks {
    fn task<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<TaskRecord>> {
        let state = match reference {
            "#1" => Some("open"),
            "#2" => Some("closed"),
            _ => None,
        };
        Box::pin(async move {
            Ok(state.map(|state| TaskRecord {
                has_linked_commits: false,
                projected_state: state.into(),
                task_type: None,
                labels: Vec::new(),
            }))
        })
    }

    fn task_id<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move { Ok(Some(reference.to_owned())) })
    }
}

/// One admitted turn end over `rule`, with the task reader production lends and the session's
/// durable waits.
async fn deliver_turn_end(rule: StoredRule, waits: WaitFixture) -> DriverOutcome {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .extend([("fixture_refs".to_owned(), json!(["#1", "#2", "#3"]))]);
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::Stop;
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let mut tasks = FixtureTasks;
    let input = DriverInput {
        project: PassProject::Project(PROJECT),
        task_queries: Some(&mut tasks),
        ..input(&mut hook, Some(SESSION), &classes, &mut admission)
    };
    let reads = fixture_wait_reads(waits);
    driver
        .evaluate_with_stop_analysis(
            input,
            StopAnalysisHost {
                reads: &reads,
                project_path: None,
                execution_home: None,
                boot_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .expect("complete the admitted fixture turn end")
}

fn no_waits() -> WaitFixture {
    WaitFixture {
        session: Some(SESSION),
        coordination_count: Some(0),
        ..WaitFixture::default()
    }
}

/// Criterion 2. Python renders a filtered for-loop whose filter reads a task
/// (safe_evaluator.py task helpers, blocking.py:697): only the open ref is named.
#[tokio::test]
async fn a_filtered_for_loop_reason_renders_open_task_refs() {
    let outcome = deliver_turn_end(
        rule(
            1941,
            "fixture-open-refs-gate",
            json!({
                "event": "turn_end",
                "mandatory": true,
                "when": "variables.get('fixture_refs')",
                "effects": [{
                    "type": "block",
                    "reason": "Open: {% for ref in variables.get('fixture_refs') \
                        if task_state_in(ref, 'open') -%}{{ ref }};{% endfor %}",
                }],
            }),
        ),
        no_waits(),
    )
    .await;
    assert_rendered(&outcome);
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert!(
        outcome
            .response
            .reason
            .as_deref()
            .is_some_and(|reason| reason.ends_with("Open: #1;")),
        "only the open ref renders: {:?}",
        outcome.response.reason,
    );
}

/// A turn-end gate whose condition reads a task and yields to an active coordination wait.
fn wait_aware_gate() -> StoredRule {
    rule(
        1951,
        "fixture-wait-aware-gate",
        json!({
            "event": "turn_end",
            "mandatory": true,
            "when": "task_state_in(variables.get('fixture_refs')[0], 'open') \
                     and not has_active_coordination_wait()",
            "effects": [{"type": "block", "reason": "Fixture open work remains"}],
        }),
    )
}

/// Criterion 3. Python's condition is false while a coordination wait is active
/// (templating.py:95-99), so the gate stays silent rather than failing closed.
#[tokio::test]
async fn an_active_coordination_wait_suppresses_a_task_reading_gate() {
    let waiting = deliver_turn_end(
        wait_aware_gate(),
        WaitFixture {
            coordination_count: Some(1),
            ..no_waits()
        },
    )
    .await;
    assert_eq!(
        waiting.response.decision,
        HookDecision::Allow,
        "an active coordination wait suppresses the gate; reason {:?}",
        waiting.response.reason,
    );
    let idle = deliver_turn_end(wait_aware_gate(), no_waits()).await;
    assert_eq!(
        idle.response.reason.as_deref().map(str::trim_end),
        Some("Rule enforced by Gobby: [fixture-wait-aware-gate]\nFixture open work remains"),
        "with no wait the gate fires on its true condition",
    );
}
