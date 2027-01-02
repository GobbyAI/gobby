#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use driver_cases::*;
use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    condition::{
        Args, HelperError,
        rule_queries::{DefinitionRecord, InvalidDefinition, RuleSelection},
        value::Value as ConditionValue,
    },
    definitions::{RuleTriggerEvent, StoredRule},
    engine::{
        allow_audit,
        driver::{DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver},
        pass::Outcome,
        tool_class::ToolClassPolicy,
    },
    event::{HookDecision, HookEventType, HookResponse, SessionSource},
    seams::{
        CheckoutFacts, NodeReadError, NodeReply, NodeRequest, PathFact, PathKind,
        memory::{ScriptedCheckout, ScriptedRead},
    },
};
use serde_json::{Map, Value, json};
use std::{
    future::{Future, ready},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[tokio::test]
async fn same_session_serializes_while_distinct_session_proceeds() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut first = event(SessionSource::Codex);
    first.data.insert("fixture_pause".into(), json!(true));
    let mut second = event(SessionSource::Codex);
    let mut other = event(SessionSource::Codex);
    let session = Uuid::from_u128(101);
    let (mut a, mut b, mut c) = (Admission(0), Admission(0), Admission(0));
    let mut cx = Context::from_waker(Waker::noop());
    let mut held = pin!(driver.evaluate(input(&mut first, Some(session), &classes, &mut a)));
    assert!(matches!(held.as_mut().poll(&mut cx), Poll::Pending));
    let mut queued = pin!(driver.evaluate(input(&mut second, Some(session), &classes, &mut b)));
    assert!(matches!(queued.as_mut().poll(&mut cx), Poll::Pending));
    assert!(
        driver
            .evaluate(input(
                &mut other,
                Some(Uuid::from_u128(102)),
                &classes,
                &mut c
            ))
            .await
            .is_ok()
    );
    assert_eq!(probe.trace().len(), 2);
}

#[tokio::test]
async fn deadline_releases_admission_without_persisting() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut paused = event(SessionSource::Codex);
    paused.data.insert("fixture_pause".into(), json!(true));
    let mut admission = Admission(0);
    let mut request = input(
        &mut paused,
        Some(Uuid::from_u128(103)),
        &classes,
        &mut admission,
    );
    request.deadline = Instant::now() + Duration::from_millis(20);
    let result = tokio::time::timeout(Duration::from_secs(1), driver.evaluate(request)).await;
    assert!(matches!(result, Ok(Err(DriverError::DeadlineExceeded))));
    assert_eq!(admission.0, 1);
    assert!(probe.variables().is_empty());
    assert_eq!(probe.loads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dropped_observation_releases_admission_without_changes() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut paused = event(SessionSource::Codex);
    paused.data.insert("fixture_pause".into(), json!(true));
    let session = Uuid::from_u128(104);
    let mut admission = Admission(0);
    {
        let mut future =
            pin!(driver.evaluate(input(&mut paused, Some(session), &classes, &mut admission)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    }
    assert_eq!(admission.0, 1);
    assert!(probe.variables().is_empty());
    let mut next = event(SessionSource::Codex);
    assert!(
        driver
            .evaluate(input(&mut next, Some(session), &classes, &mut admission))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn every_provider_supplies_its_read_only_capability_fact() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let cases = [
        (SessionSource::Agy, false),
        (SessionSource::Claude, true),
        (SessionSource::Droid, false),
        (SessionSource::Git, false),
        (SessionSource::Grok, false),
        (SessionSource::Codex, false),
        (SessionSource::Pipeline, false),
        (SessionSource::Unknown, false),
    ];
    for (index, (source, expected)) in cases.into_iter().enumerate() {
        let mut hook = event(source);
        let mut admission = Admission(0);
        assert!(
            driver
                .evaluate(input(
                    &mut hook,
                    Some(Uuid::from_u128(105)),
                    &classes,
                    &mut admission
                ))
                .await
                .is_ok()
        );
        assert_eq!(probe.trace()[index].can_rewrite_input, expected);
    }
}

/// core.py:305 allows an event with no trigger before any load; the lifecycle returns first
/// (lifecycle.rs:254), so an empty list reaching the pass is refused unread.
#[tokio::test]
async fn empty_trigger_list_does_not_evaluate() {
    let probe = Arc::new(Probe::default());
    let mut lifecycle = ObserveNote::standard(probe.clone());
    lifecycle.triggers = Vec::new();
    let driver = subject(vec![note_row()], probe.clone(), Arc::new(lifecycle));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    assert!(matches!(
        driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(106)),
                &classes,
                &mut admission
            ))
            .await,
        Err(DriverError::InputUnavailable)
    ));
    assert_eq!(probe.loads.load(Ordering::SeqCst), 0);
}

/// A lifecycle that hands the pass the next scripted trigger list on each run.
struct TriggerScript {
    lists: std::sync::Mutex<Vec<Vec<RuleTriggerEvent>>>,
}

impl TriggerScript {
    fn new(lists: Vec<Vec<RuleTriggerEvent>>) -> Self {
        Self {
            lists: std::sync::Mutex::new(lists),
        }
    }
}

impl DriverLifecycle for TriggerScript {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let triggers = self.lists.lock().expect("fixture trigger script").remove(0);
            let result = pass
                .evaluate(
                    &triggers,
                    &context.event.data,
                    context.variables,
                    &Map::new(),
                    PassMode::Full,
                )
                .await?;
            Ok(DriverOutcome {
                response: result.response,
                eager_changes: result.eager_changes,
                staged_effects: Default::default(),
                outcome: result.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

/// A mandatory rule on `trigger` at `priority` that sets `variable` to true and
/// `fixture_last` to `order`.
fn trigger_rule(id: u128, trigger: &str, priority: i32, variable: &str, order: u64) -> StoredRule {
    StoredRule {
        priority,
        ..marker(
            id,
            variable,
            &[],
            json!({
                "event": trigger,
                "mandatory": true,
                "effects": [
                    {"type": "set_variable", "variable": variable, "value": true},
                    {"type": "set_variable", "variable": "fixture_last", "value": order},
                ],
            }),
        )
    }
}

/// One pass of `hook_type` per scripted trigger list on one driver over `rows`, each from
/// empty session variables: the eager changes of each pass.
async fn scripted_passes(
    probe: &Arc<Probe>,
    rows: Vec<StoredRule>,
    hook_type: HookEventType,
    lists: Vec<Vec<RuleTriggerEvent>>,
) -> Vec<Result<Map<String, Value>, DriverError>> {
    let runs = lists.len();
    let driver = subject(rows, probe.clone(), Arc::new(TriggerScript::new(lists)));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut changes = Vec::new();
    for run in 0..runs {
        let mut hook = event(SessionSource::Codex);
        hook.event_type = hook_type;
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(130 + run as u128)),
                &classes,
                &mut admission,
            ))
            .await;
        changes.push(outcome.map(|outcome| outcome.eager_changes));
        // Each pass starts from empty session variables.
        probe.persisted.lock().expect("fixture variables").clear();
    }
    changes
}

fn changes(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

/// core.py:281 resolves a prompt submit to [turn_start, before_agent] (event_utils.py:125-154);
/// rule_selection.py:28-64 loads both triggers' rules in one list ordered by
/// (priority, trigger_index, name), and the pass evaluates that list once.
#[tokio::test]
async fn prompt_submit_runs_one_pass_over_both_triggers() {
    let probe = Arc::new(Probe::default());
    // Source order is the sorted order: the before_agent rule's priority 5 runs before the
    // turn_start rule's priority 10, so the turn_start rule writes `fixture_last` last.
    let rows = vec![
        trigger_rule(140, "before_agent", 5, "fixture_before_agent", 1),
        trigger_rule(141, "turn_start", 10, "fixture_turn_start", 2),
        trigger_rule(142, "turn_end", 10, "fixture_turn_end", 3),
    ];
    let passes = scripted_passes(
        &probe,
        rows,
        HookEventType::BeforeAgent,
        vec![vec![
            RuleTriggerEvent::TurnStart,
            RuleTriggerEvent::BeforeAgent,
        ]],
    )
    .await;
    assert_eq!(
        passes,
        vec![Ok(changes(&[
            ("fixture_before_agent", json!(true)),
            ("fixture_turn_start", json!(true)),
            ("fixture_last", json!(2)),
        ]))]
    );
    assert_eq!(
        *probe.load_triggers.lock().expect("fixture load triggers"),
        vec![vec![
            RuleTriggerEvent::TurnStart,
            RuleTriggerEvent::BeforeAgent
        ]]
    );
}

/// evaluation.py:580 binds `event` to the hook event itself, so every rule of the pass,
/// whichever trigger selected it, sees the hook's own type (events.py:45 `before_agent`).
#[tokio::test]
async fn every_rule_of_a_two_trigger_pass_sees_the_hook_type() {
    let probe = Arc::new(Probe::default());
    let rows = vec![
        marker(
            150,
            "fixture_start_saw_hook",
            &[],
            json!({"event": "turn_start", "mandatory": true, "when": "event.event_type == 'before_agent'"}),
        ),
        marker(
            151,
            "fixture_agent_saw_hook",
            &[],
            json!({"event": "before_agent", "mandatory": true, "when": "event.event_type == 'before_agent'"}),
        ),
    ];
    let passes = scripted_passes(
        &probe,
        rows,
        HookEventType::BeforeAgent,
        vec![vec![
            RuleTriggerEvent::TurnStart,
            RuleTriggerEvent::BeforeAgent,
        ]],
    )
    .await;
    assert_eq!(
        passes,
        vec![Ok(changes(&[
            ("fixture_start_saw_hook", json!(true)),
            ("fixture_agent_saw_hook", json!(true)),
        ]))]
    );
}

/// core.py:281 resolves a stop to [turn_end, stop] (event_utils.py:125-154, `_is_turn_end_event`
/// :75-77); rule_selection.py:28-64 runs both triggers' rules in one pass.
#[tokio::test]
async fn stop_runs_one_pass_over_turn_end_and_stop() {
    let probe = Arc::new(Probe::default());
    let rows = vec![
        trigger_rule(160, "turn_end", 10, "fixture_turn_end", 1),
        trigger_rule(161, "stop", 20, "fixture_stop", 2),
    ];
    let passes = scripted_passes(
        &probe,
        rows,
        HookEventType::Stop,
        vec![vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop]],
    )
    .await;
    assert_eq!(
        passes,
        vec![Ok(changes(&[
            ("fixture_turn_end", json!(true)),
            ("fixture_stop", json!(true)),
            ("fixture_last", json!(2)),
        ]))]
    );
    assert_eq!(
        *probe.load_triggers.lock().expect("fixture load triggers"),
        vec![vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop]]
    );
}

/// core.py:504 keys the rule cache by the whole trigger tuple. After the compact bypass drops
/// turn_end (core.py:289-300), a stop's [stop] list must not reuse the [turn_end, stop] entry.
#[tokio::test]
async fn rule_cache_is_keyed_by_the_whole_trigger_list() {
    let probe = Arc::new(Probe::default());
    let rows = vec![
        trigger_rule(170, "turn_end", 10, "fixture_turn_end", 1),
        trigger_rule(171, "stop", 20, "fixture_stop", 2),
    ];
    let passes = scripted_passes(
        &probe,
        rows,
        HookEventType::Stop,
        vec![
            vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop],
            vec![RuleTriggerEvent::Stop],
        ],
    )
    .await;
    assert_eq!(
        passes,
        vec![
            Ok(changes(&[
                ("fixture_turn_end", json!(true)),
                ("fixture_stop", json!(true)),
                ("fixture_last", json!(2)),
            ])),
            Ok(changes(&[
                ("fixture_stop", json!(true)),
                ("fixture_last", json!(2)),
            ])),
        ]
    );
    assert_eq!(
        *probe.load_triggers.lock().expect("fixture load triggers"),
        vec![
            vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop],
            vec![RuleTriggerEvent::Stop],
        ]
    );
}

/// rule_selection.py:42-46 skips a row it already took, so a repeated trigger evaluates its
/// rules once rather than refusing the pass.
#[tokio::test]
async fn repeated_trigger_is_not_refused() {
    let probe = Arc::new(Probe::default());
    let passes = scripted_passes(
        &probe,
        vec![trigger_rule(180, "turn_end", 10, "fixture_turn_end", 1)],
        HookEventType::Stop,
        vec![vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::TurnEnd]],
    )
    .await;
    assert_eq!(
        passes,
        vec![Ok(changes(&[
            ("fixture_turn_end", json!(true)),
            ("fixture_last", json!(1)),
        ]))]
    );
}

#[tokio::test]
async fn separate_fact_is_visible_to_condition_without_persistence() {
    let probe = Arc::new(Probe::default());
    let mut lifecycle = ObserveNote::standard(probe.clone());
    lifecycle
        .facts
        .insert("fixture_label".into(), json!("sample"));
    let driver = subject(vec![fact_row()], probe.clone(), Arc::new(lifecycle));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(107)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture pass");
    assert_eq!(
        result.eager_changes.get("fixture_fact_seen"),
        Some(&json!(true))
    );
    assert!(!result.eager_changes.contains_key("fixture_label"));
    assert!(!probe.variables().contains_key("fixture_label"));
}

#[tokio::test]
async fn native_driver_binds_argument_only_condition_helpers() {
    let probe = Arc::new(Probe::default());
    let cases = [
        (
            "review_consumed",
            "shell_command_consumes_code_review('git -C fixture commit')",
        ),
        (
            "index_used",
            "shell_command_invokes_gcode(command='gcode outline fixture.rs')",
        ),
        (
            "review_run",
            "shell_command_runs_ocr_review('ocr delegate rule fixture.rs')",
        ),
        (
            "preview_only",
            "not shell_command_runs_ocr_review('ocr delegate preview')",
        ),
    ];
    let rows = (200u128..)
        .zip(&cases)
        .map(|(id, (variable, when))| {
            marker(id, variable, &[], json!({"mandatory": true, "when": when}))
        })
        .collect();
    let driver = subject(rows, probe.clone(), Arc::new(ObserveNote::standard(probe)));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(121)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture pass");
    for (variable, _) in cases {
        assert_eq!(
            outcome.eager_changes.get(variable),
            Some(&json!(true)),
            "{variable}"
        );
    }
}

#[tokio::test]
async fn native_driver_renders_argument_only_template_helpers() {
    let probe = Arc::new(Probe::default());
    let rule = marker(
        210,
        "template-display",
        &[],
        json!({"mandatory": true, "effects": [{
            "type": "set_display_content",
            "template": "{{ 'indexed' if shell_command_invokes_gcode(command='gcode outline fixture.rs') else 'unindexed' }}"
        }]}),
    );
    let driver = subject(
        vec![rule],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe)),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(121)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture pass");
    assert_eq!(result.response.display_content.as_deref(), Some("indexed"));
}

#[tokio::test]
async fn completed_pass_persists_note_and_counts_once() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let session = Uuid::from_u128(108);
    for expected in [Some(json!(true)), None] {
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        let result = driver
            .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
            .await
            .expect("fixture pass");
        assert_eq!(result.eager_changes.get("fixture_seen"), expected.as_ref());
        assert_eq!(admission.0, 1);
    }
    assert_eq!(probe.variables().get("fixture_seen"), Some(&json!(true)));
    assert_eq!(
        probe.trace()[1].variables.get("fixture_seen"),
        Some(&json!(true))
    );
    let total: u64 = driver
        .outcome_snapshot()
        .values()
        .map(|c| c.zero_match + c.matched_allow + c.mutating + c.block)
        .sum();
    assert_eq!(total, 2);
}

#[tokio::test]
async fn completed_driver_pass_offers_its_allow_audit_line() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![
            note_row(),
            StoredRule {
                id: Uuid::from_u128(2),
                name: "fixture-skipped".into(),
                ..fact_row()
            },
        ],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let session = Uuid::from_u128(108);
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
        .await
        .expect("fixture pass");
    let timestamp = "2026-01-02T03:04:05+00:00";
    let mut lines = Vec::new();
    let outcome = allow_audit::complete(outcome, timestamp, |line| {
        lines.push(line);
        Ok(())
    });

    assert_eq!(
        outcome.eager_changes.get("fixture_seen"),
        Some(&json!(true))
    );
    assert_eq!(admission.0, 1);
    assert_eq!(lines.len(), 1, "one matched rule offers one allow line");
    let mut line: Value = serde_json::from_str(&lines[0]).expect("audit line is JSON");
    let latency = line
        .as_object_mut()
        .and_then(|row| row.remove("latency_ms"))
        .and_then(|value| value.as_f64())
        .expect("audit line has numeric latency");
    assert!(latency.is_finite() && latency >= 0.0);
    assert_eq!(
        line,
        json!({
            "event": hook.event_type.as_str(),
            "result": "allow",
            "rule_name": "fixture-note",
            "session_id": session.to_string(),
            "timestamp": timestamp,
        })
    );
}

const REMOTE_CWD: &str = "/synthetic/node/checkout/subdir";
const REMOTE_ROOT: &str = "/synthetic/node/checkout";

#[tokio::test]
async fn native_path_helper_anchors_to_the_admitted_node_project() {
    let machine = Uuid::from_u128(511);
    let project = Uuid::from_u128(512);
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![marker(
            210,
            "fixture_path_matched",
            &[],
            json!({
                "mandatory": true,
                "when": "write_paths_match(event.data, {'file_path': 'link.md'}, './docs/report[.]md') and not write_paths_match(event.data, {'file_path': 'link.md'}, './subdir/link[.]md')",
            }),
        )],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe)),
    )
    .with_node_checkout(move || {
        let facts = CheckoutFacts {
            root: REMOTE_ROOT.into(),
            project_id: project.to_string(),
            home: "/synthetic/node".into(),
            temp_dir: "/synthetic/tmp".into(),
            files: Vec::new(),
        };
        let request = |paths| NodeRequest::Files {
            cwd: REMOTE_CWD.into(),
            paths,
            read_limit: None,
        };
        outside_worktree(ScriptedCheckout::new([
            ScriptedRead {
                machine_id: machine,
                request: request(vec![]),
                reply: Ok(NodeReply::Files(facts.clone())),
            },
            ScriptedRead {
                machine_id: machine,
                request: request(vec!["link.md".into()]),
                reply: Ok(NodeReply::Files(CheckoutFacts {
                    files: vec![PathFact {
                        path: "link.md".into(),
                        resolved: format!("{REMOTE_ROOT}/docs/report.md"),
                        kind: PathKind::File,
                        checkout_root: Some(REMOTE_ROOT.into()),
                        git_common_dir: None,
                        project_root: Some(REMOTE_ROOT.into()),
                        project_id: Some(project.to_string()),
                        data: None,
                        truncated: false,
                    }],
                    ..facts
                })),
            },
        ]), DirTest::Here)
    });
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.cwd = Some(REMOTE_CWD.into());
    hook.machine_id = Some(Uuid::from_u128(513).to_string());
    hook.data.insert("cwd".into(), json!(REMOTE_CWD));
    hook.data
        .insert("project_path".into(), json!("/synthetic/payload/project"));
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(DriverInput {
            project: PassProject::Project(project),
            checkout_origin: EpochScope::Remote(machine),
            ..input(
                &mut hook,
                Some(Uuid::from_u128(122)),
                &classes,
                &mut admission,
            )
        })
        .await
        .expect("fixture pass");
    assert_eq!(
        outcome.eager_changes.get("fixture_path_matched"),
        Some(&json!(true))
    );
}

async fn evaluate_remote_checkout(
    node_available: bool,
) -> Result<gobby_workflows::engine::driver::DriverOutcome, DriverError> {
    let probe = Arc::new(Probe::default());
    let machine = Uuid::from_u128(501);
    let driver = subject(
        vec![StoredRule {
            definition: Some(json!({
                "event": "turn_end", "mandatory": true,
                "when": "'/synthetic/node/checkout' in event.data.canonical_git_operation_roots",
                "effects": [{"type": "set_variable", "variable": "fixture_seen", "value": true}],
            })),
            ..note_row()
        }],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    )
    .with_node_checkout(move || {
        let reply = if node_available {
            Ok(NodeReply::Files(CheckoutFacts {
                root: REMOTE_ROOT.into(),
                project_id: "fixture-project".into(),
                home: "/synthetic/node".into(),
                temp_dir: "/synthetic/tmp".into(),
                files: vec![PathFact {
                    path: REMOTE_CWD.into(),
                    resolved: REMOTE_CWD.into(),
                    kind: PathKind::Dir,
                    checkout_root: Some(REMOTE_ROOT.into()),
                    git_common_dir: None,
                    project_root: Some(REMOTE_ROOT.into()),
                    project_id: None,
                    data: None,
                    truncated: false,
                }],
            }))
        } else {
            Err(NodeReadError::TransportClosed)
        };
        outside_worktree(
            ScriptedCheckout::new([ScriptedRead {
                machine_id: machine,
                request: NodeRequest::Files {
                    cwd: REMOTE_CWD.into(),
                    paths: vec![REMOTE_CWD.into()],
                    read_limit: None,
                },
                reply,
            }]),
            DirTest::Operation,
        )
    });
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.cwd = Some(REMOTE_CWD.into());
    hook.machine_id = Some(Uuid::from_u128(502).to_string());
    hook.data = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "git -C /synthetic/node/checkout/subdir merge --ff-only fixture"},
    })
    .as_object()
    .expect("fixture object")
    .clone();
    let mut admission = Admission(0);
    let result = driver
        .evaluate(DriverInput {
            checkout_origin: EpochScope::Remote(machine),
            ..input(
                &mut hook,
                Some(Uuid::from_u128(109)),
                &classes,
                &mut admission,
            )
        })
        .await;
    assert_eq!(admission.0, 1);
    result
}

#[tokio::test]
async fn normalized_rule_input_uses_the_admitted_node_checkout() {
    let outcome = evaluate_remote_checkout(true).await.expect("fixture pass");
    assert_eq!(
        outcome.eager_changes.get("fixture_seen"),
        Some(&json!(true))
    );
}

#[tokio::test]
async fn unavailable_node_checkout_returns_no_rule_verdict() {
    let result = evaluate_remote_checkout(false).await;
    assert!(matches!(result, Err(DriverError::InputUnavailable)));
}

#[tokio::test]
async fn block_only_replay_keeps_the_gate_without_persisting_nonblock_effects() {
    let probe = Arc::new(Probe::default());
    let note = StoredRule {
        definition: Some(json!({
            "event": "before_tool", "mandatory": true,
            "effects": [{"type": "set_variable", "variable": "fixture_seen", "value": true}],
        })),
        ..note_row()
    };
    let block = StoredRule {
        id: Uuid::from_u128(2),
        name: "fixture-block".into(),
        priority: 20,
        definition: Some(json!({
            "event": "before_tool", "mandatory": true,
            "effects": [{"type": "block", "reason": "Synthetic input declined"}],
        })),
        ..note_row()
    };
    let driver = subject(
        vec![note, block],
        probe.clone(),
        Arc::new(ObserveNote {
            triggers: vec![RuleTriggerEvent::BeforeTool],
            mode: PassMode::BlockEffectsOnly,
            ..ObserveNote::standard(probe.clone())
        }),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::BeforeTool;
    hook.data.insert("tool_name".into(), json!("Read"));
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(503)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("completed replay");

    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(
        probe.block_audit.lock().expect("audit rows").as_slice(),
        [("fixture-block".to_owned(), "-".to_owned())]
    );
    assert_eq!(admission.0, 1);
    assert!(
        outcome.eager_changes.is_empty(),
        "replay suppresses variable effects"
    );
    assert!(
        probe.variables().is_empty(),
        "replay persisted no variables"
    );
}

struct ProjectedStepReplay;

impl DriverLifecycle for ProjectedStepReplay {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let triggers = [RuleTriggerEvent::BeforeTool];
            let facts = Map::new();
            let mut variables = context.variables.clone();
            variables.insert("current_step".into(), json!("  fixture-projected  "));
            let full = pass
                .evaluate(
                    &triggers,
                    &context.event.data,
                    &variables,
                    &facts,
                    PassMode::Full,
                )
                .await?;
            assert!(full.gates.is_empty());
            let mut replay_data = context.event.data.clone();
            replay_data.insert("fixture_replay".into(), json!(true));
            variables.insert("current_step".into(), json!("fixture-replay"));
            let replay = pass
                .evaluate(
                    &triggers,
                    &replay_data,
                    &variables,
                    &facts,
                    PassMode::BlockEffectsOnly,
                )
                .await?;
            Ok(DriverOutcome {
                response: replay.response,
                eager_changes: full.eager_changes,
                staged_effects: Default::default(),
                outcome: replay.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

#[tokio::test]
async fn replay_block_audit_uses_the_projected_full_pass_step_without_persisting_it() {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("current_step".into(), json!("fixture-stored"));
    let driver = subject(
        vec![StoredRule {
            name: "fixture-block".into(),
            definition: Some(json!({
                "event": "before_tool", "mandatory": true,
                "when": "event.data.fixture_replay == true",
                "effects": [{"type": "block", "reason": "Synthetic replay declined"}],
            })),
            ..note_row()
        }],
        probe.clone(),
        Arc::new(ProjectedStepReplay),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::BeforeTool;
    hook.data.insert("tool_name".into(), json!("Read"));
    hook.data.insert("fixture_replay".into(), json!(false));
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(504)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("completed replay");

    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(admission.0, 1);
    assert!(outcome.eager_changes.is_empty());
    assert_eq!(
        probe.variables().get("current_step"),
        Some(&json!("fixture-stored"))
    );
    assert_eq!(
        probe.block_audit.lock().expect("audit rows").as_slice(),
        [("fixture-block".to_owned(), "fixture-projected".to_owned())]
    );
}

struct FinalBlockReason(Option<&'static str>);

impl DriverLifecycle for FinalBlockReason {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let mut completed = pass
                .evaluate(
                    &[RuleTriggerEvent::BeforeTool],
                    &context.event.data,
                    context.variables,
                    &Map::new(),
                    PassMode::Full,
                )
                .await?;
            assert_eq!(completed.response.decision, HookDecision::Block);
            completed.response.reason = self.0.map(str::to_owned);
            Ok(DriverOutcome {
                response: completed.response,
                eager_changes: completed.eager_changes,
                staged_effects: Default::default(),
                outcome: completed.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

#[tokio::test]
async fn final_block_audit_names_the_response_without_a_header() {
    for (reason, extra_name) in [
        (Some("Rule enforced by Gobby: [fixture-block]"), None),
        (
            Some("Rule enforced by Gobby: [fixture-final]"),
            Some("fixture-final"),
        ),
        (Some("Synthetic final decline"), Some("rule-engine-block")),
        (None, Some("rule-engine-block")),
    ] {
        let probe = Arc::new(Probe::default());
        probe
            .persisted
            .lock()
            .expect("fixture variables")
            .insert("current_step".into(), json!("fixture-step"));
        let driver = subject(
            vec![StoredRule {
                name: "fixture-block".into(),
                definition: Some(json!({
                    "event": "before_tool", "mandatory": true,
                    "effects": [{"type": "block", "reason": "Synthetic gate declined"}],
                })),
                ..note_row()
            }],
            probe.clone(),
            Arc::new(FinalBlockReason(reason)),
        );
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        hook.event_type = HookEventType::BeforeTool;
        hook.data.insert("tool_name".into(), json!("Read"));
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(505)),
                &classes,
                &mut admission,
            ))
            .await
            .expect("completed final block");

        assert_eq!(outcome.response.decision, HookDecision::Block);
        assert_eq!(outcome.response.reason.as_deref(), reason);
        let expected = std::iter::once("fixture-block")
            .chain(extra_name)
            .map(|name| (name.to_owned(), "fixture-step".to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(
            *probe.block_audit.lock().expect("audit rows"),
            expected,
            "audit rows for {reason:?}"
        );
    }
}

/// Asks the lent checkout helpers about a relative path, and answers as a variable.
struct MatchesWritePath;

impl DriverLifecycle for MatchesWritePath {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let args = [
                json!({}),
                json!({"file_path": "docs/a.md"}),
                json!("/synthetic/work/docs/.*"),
            ];
            let args = Args {
                positional: args
                    .iter()
                    .map(|value| ConditionValue::from_json(value).expect("a condition value"))
                    .collect(),
                keywords: Vec::new(),
            };
            let answer = pass.checkout().map(|checkout| {
                checkout
                    .call(None, None, context.variables, "write_paths_match", args)
                    .expect("the matcher answers")
                    .to_json()
            });
            Ok(DriverOutcome {
                response: Default::default(),
                eager_changes: answer
                    .map(|answer| ("fixture_match".to_owned(), answer))
                    .into_iter()
                    .collect(),
                staged_effects: Default::default(),
                outcome: Outcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

/// The driver lends the helpers over the delivery's own checkout.
#[tokio::test]
async fn the_lent_checkout_helpers_read_from_the_delivery_directory() {
    let probe = Arc::new(Probe::default());
    let driver = subject(vec![], probe, Arc::new(MatchesWritePath));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.cwd = Some("/synthetic/work".into());
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(505)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("completed lifecycle");
    assert_eq!(
        outcome.eager_changes.get("fixture_match"),
        Some(&json!(true))
    );
}

#[tokio::test]
async fn unavailable_source_is_a_typed_nonverdict() {
    let probe = Arc::new(Probe::default());
    probe.unavailable.store(true, Ordering::SeqCst);
    let driver = subject(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    assert!(matches!(
        driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(109)),
                &classes,
                &mut admission
            ))
            .await,
        Err(DriverError::DefinitionsUnavailable)
    ));
    assert!(probe.variables().is_empty());
    assert!(driver.outcome_snapshot().is_empty());
}

#[tokio::test]
async fn spawned_agent_fact_comes_from_the_session_snapshot() {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("is_spawned_agent".into(), json!(true));
    let driver = subject(
        vec![],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    assert!(
        driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(110)),
                &classes,
                &mut admission
            ))
            .await
            .is_ok()
    );
    assert!(probe.trace()[0].is_spawned_agent);
}

/// A turn-end rule that records its own selection as `variable`.
fn marker(id: u128, variable: &str, tags: &[&str], extra: Value) -> StoredRule {
    let mut body = json!({
        "event": "turn_end",
        "effects": [{"type": "set_variable", "variable": variable, "value": true}],
    });
    body.as_object_mut()
        .expect("fixture body")
        .extend(extra.as_object().expect("fixture fields").clone());
    StoredRule {
        id: Uuid::from_u128(id),
        name: format!("fixture-{variable}"),
        definition: Some(body),
        tags: tags.iter().map(|&tag| tag.to_owned()).collect(),
        ..note_row()
    }
}

#[tokio::test]
async fn ordinary_rule_cannot_write_the_chat_clear_marker() {
    let probe = Arc::new(Probe::default());
    let driver = subject(
        vec![
            marker(1, "_web_chat_cleared", &[], json!({"mandatory": true})),
            marker(2, "fixture_visible", &[], json!({"mandatory": true})),
        ],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe)),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::Stop;
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(111)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture turn-end evaluation");

    assert_eq!(
        outcome.eager_changes.get("fixture_visible"),
        Some(&Value::Bool(true))
    );
    assert!(!outcome.eager_changes.contains_key("_web_chat_cleared"));
}

fn definition(name: &str, rules: &[&str], include: &[&str], exclude: &[&str]) -> DefinitionRecord {
    let owned = |values: &[&str]| values.iter().map(|&value| value.to_owned()).collect();
    DefinitionRecord {
        name: name.to_owned(),
        enabled: true,
        rule_selection: RuleSelection {
            name: name.to_owned(),
            rules: owned(rules),
            include: owned(include),
            exclude: owned(exclude),
        },
        ..DefinitionRecord::default()
    }
}

fn define(probe: &Probe, name: &str, record: DefinitionRecord) {
    probe
        .definitions
        .lock()
        .expect("fixture definitions")
        .insert(name.to_owned(), Ok(Some(Ok(record))));
}

fn markers(names: &[&str]) -> Result<Vec<String>, DriverError> {
    Ok(names.iter().map(|&name| name.to_owned()).collect())
}

struct AgentPass {
    /// The markers the pass set, sorted.
    selected: Result<Vec<String>, DriverError>,
    counted: u64,
}

/// One pass of a session whose `_agent_type` is `agent_type`, over five marker rules.
async fn agent_pass(
    probe: &Arc<Probe>,
    agent_type: &str,
    event_type: HookEventType,
    project: PassProject,
) -> AgentPass {
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("_agent_type".into(), json!(agent_type));
    let driver = subject(
        vec![
            marker(1, "mandatory", &[], json!({"mandatory": true})),
            marker(2, "baseline", &["default"], json!({})),
            marker(3, "picked", &["picked"], json!({})),
            marker(4, "scoped", &["picked"], json!({"agent_scope": ["quartz"]})),
            marker(
                5,
                "body_scoped",
                &["picked"],
                json!({"agent_scope": ["onyx"]}),
            ),
        ],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = event_type;
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(DriverInput {
            project,
            ..input(
                &mut hook,
                Some(Uuid::from_u128(111)),
                &classes,
                &mut admission,
            )
        })
        .await;
    let counted: u64 = driver
        .outcome_snapshot()
        .values()
        .map(|c| c.zero_match + c.matched_allow + c.mutating + c.block)
        .sum();
    AgentPass {
        selected: outcome.map(|outcome| {
            let mut keys: Vec<String> = outcome.eager_changes.keys().cloned().collect();
            keys.sort();
            keys
        }),
        counted,
    }
}

/// core.py:539-584: agent and step tool enforcement is not ported, so a before-tool event of a
/// session with an agent type is refused unread, even when its definition resolves.
#[tokio::test]
async fn born_passing_before_tool_refuses_a_named_definition() {
    for name in ["quartz", "default"] {
        let probe = Arc::new(Probe::default());
        define(&probe, name, definition(name, &[], &["*"], &[]));
        let run = agent_pass(
            &probe,
            name,
            HookEventType::BeforeTool,
            PassProject::GlobalOnly,
        )
        .await;
        assert_eq!(run.selected, Err(DriverError::SeamUnavailable), "{name}");
        assert!(probe.trace().is_empty(), "{name}");
        assert_eq!(probe.loads.load(Ordering::SeqCst), 0, "{name}");
        assert!(
            probe.named.lock().expect("fixture reads").is_empty(),
            "{name}"
        );
        assert_eq!(run.counted, 0, "{name}");
    }
}

/// rule_selection.py:121-130, selectors.py:88-116: a resolved definition selects by its own
/// rules and selectors, so the `default` tag alone selects nothing.
#[tokio::test]
async fn resolved_definition_selects_its_own_rules() {
    let mut renamed = definition("quartz", &[], &["tag:picked"], &[]);
    // rule_selection.py:166-167: the body's own name wins. `agent_scope` must match both it
    // (selectors.py:94) and the session's `_agent_type` (core.py:510-511).
    renamed.rule_selection.name = "onyx".into();
    let cases = [
        (
            "include",
            "quartz",
            definition("quartz", &[], &["tag:picked"], &[]),
            vec!["mandatory", "picked", "scoped"],
        ),
        (
            "explicit",
            "quartz",
            definition("quartz", &["fixture-picked"], &[], &[]),
            vec!["mandatory", "picked"],
        ),
        (
            "exclude",
            "quartz",
            definition("quartz", &[], &["*"], &["tag:picked"]),
            vec!["baseline", "mandatory"],
        ),
        ("body name", "quartz", renamed, vec!["mandatory", "picked"]),
        (
            "default",
            "default",
            definition("default", &[], &["tag:picked"], &[]),
            vec!["mandatory", "picked"],
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (case, name, record, rules) in cases {
        let probe = Arc::new(Probe::default());
        define(&probe, name, record);
        let run = agent_pass(&probe, name, HookEventType::Stop, PassProject::GlobalOnly).await;
        actual.push((case, run.selected));
        expected.push((case, markers(&rules)));
    }
    assert_eq!(actual, expected);
}

/// rule_selection.py:132-139, selectors.py:162: a missing or disabled definition keeps mandatory
/// rules only; `default` with no row is unbound and gets the baseline.
#[tokio::test]
async fn unresolved_definition_keeps_mandatory_rules_only() {
    let disabled = DefinitionRecord {
        enabled: false,
        ..definition("quartz", &[], &["*"], &[])
    };
    let cases = [
        ("missing", "quartz", None, vec!["mandatory"]),
        ("disabled", "quartz", Some(disabled), vec!["mandatory"]),
        ("default", "default", None, vec!["baseline", "mandatory"]),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (case, name, record, rules) in cases {
        let probe = Arc::new(Probe::default());
        if let Some(record) = record {
            define(&probe, name, record);
        }
        let run = agent_pass(&probe, name, HookEventType::Stop, PassProject::GlobalOnly).await;
        actual.push((case, run.selected));
        expected.push((case, markers(&rules)));
    }
    assert_eq!(actual, expected);
}

/// rule_selection.py:160, storage/definitions/agents.py:395-410: the row is looked up by name in
/// the pass's project, where the reader lets a project row shadow the global one.
#[tokio::test]
async fn definition_is_read_by_name_in_the_pass_project() {
    let project = Uuid::from_u128(77);
    let mut asked = Vec::new();
    for scope in [PassProject::GlobalOnly, PassProject::Project(project)] {
        let probe = Arc::new(Probe::default());
        define(&probe, "quartz", definition("quartz", &[], &["*"], &[]));
        agent_pass(&probe, "quartz", HookEventType::Stop, scope).await;
        asked.push(probe.named.lock().expect("fixture reads").clone());
    }
    assert_eq!(
        asked,
        [
            vec![("quartz".to_owned(), None)],
            vec![("quartz".to_owned(), Some(project.to_string()))],
        ]
    );
}

/// rule_selection.py:169-170, hooks.py:864-868: an invalid body or a failed read ends the
/// evaluation with nothing merged or counted. Observers may already have run (core.py:504-520).
#[tokio::test]
async fn unreadable_definition_is_a_typed_nonverdict() {
    let cases = [
        (
            "invalid body",
            Ok(Some(Err(InvalidDefinition {
                terminal_backend: false,
            }))),
            DriverError::DefinitionsUnavailable,
        ),
        (
            "read deadline",
            Err(HelperError::Deadline),
            DriverError::DeadlineExceeded,
        ),
        // hooks.py:889-895: a canceled statement counts as a timeout.
        (
            "read canceled",
            Err(HelperError::Cancelled),
            DriverError::DeadlineExceeded,
        ),
        (
            "read failure",
            Err(HelperError::Seam),
            DriverError::SeamUnavailable,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (case, answer, error) in cases {
        let probe = Arc::new(Probe::default());
        probe
            .definitions
            .lock()
            .expect("fixture definitions")
            .insert("quartz".into(), answer);
        let run = agent_pass(
            &probe,
            "quartz",
            HookEventType::Stop,
            PassProject::GlobalOnly,
        )
        .await;
        let changed = probe.variables().len() - 1;
        actual.push((case, run.selected, changed, run.counted));
        expected.push((case, Err::<Vec<String>, _>(error), 0_usize, 0_u64));
    }
    assert_eq!(actual, expected);
}

/// A store whose every load fails with the given error and counts in its own counter;
/// merges land in `probe.persisted`.
struct FailedLoad(Arc<Probe>, DriverError, Arc<AtomicUsize>);

impl DriverStore for FailedLoad {
    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.2.fetch_add(1, Ordering::SeqCst);
        Box::pin(ready(Err(self.1.clone())))
    }
    fn mark_defaults_loaded(&self, _session_id: Uuid) -> BoxFut<'_, Result<(), DriverError>> {
        let mut persisted = self.0.persisted.lock().expect("fixture variables");
        persisted.insert("_variable_defaults_loaded".into(), json!(true));
        Box::pin(ready(Ok(())))
    }
    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        changes: &'a Map<String, Value>,
        _claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        let mut persisted = self.0.persisted.lock().expect("fixture variables");
        persisted.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
        Box::pin(ready(Ok(())))
    }
    fn audit<'a>(
        &'a self,
        _session_id: Uuid,
        _step: &'a str,
        _tool_name: &'a str,
        _rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(ready(()))
    }
}

fn failed_load_subject(
    probe: &Arc<Probe>,
    error: DriverError,
) -> (impl RuleDriver, Arc<AtomicUsize>) {
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .insert("fixture_prior".into(), json!("kept"));
    let session_loads = Arc::new(AtomicUsize::new(0));
    let driver = subject_with_store(
        vec![note_row()],
        probe.clone(),
        Arc::new(ObserveNote::standard(probe.clone())),
        FailedLoad(probe.clone(), error, session_loads.clone()),
    );
    (driver, session_loads)
}

// hooks.py:387-412,838: off stop, a failed load continues with empty variables and no merge.
#[tokio::test]
async fn failed_load_off_stop_runs_the_pass_without_merging() {
    let probe = Arc::new(Probe::default());
    let (driver, session_loads) = failed_load_subject(&probe, DriverError::SeamUnavailable);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::AfterAgent;
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(112)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("a failed load off stop still evaluates");
    assert_eq!(admission.0, 1);
    assert_eq!(session_loads.load(Ordering::SeqCst), 1);
    assert_eq!(probe.trace().len(), 1);
    // hooks.py:454-470: the pass sees the defaults marker, and nothing is stored (:471).
    assert_eq!(
        probe.trace()[0].variables,
        Map::from_iter([("_variable_defaults_loaded".to_owned(), json!(true))])
    );
    assert!(result.eager_changes.is_empty());
    assert_eq!(
        probe.variables(),
        Map::from_iter([("fixture_prior".to_owned(), json!("kept"))])
    );
    let total: u64 = driver
        .outcome_snapshot()
        .values()
        .map(|c| c.zero_match + c.matched_allow + c.mutating + c.block)
        .sum();
    assert_eq!(total, 1);
}

// Documented difference to hooks.py:387-412: empty variables would skip the session's rules, so a
// tool decision refuses where Python continues.
#[tokio::test]
async fn failed_load_refuses_a_tool_decision() {
    for kind in [HookEventType::BeforeTool, HookEventType::PermissionRequest] {
        let probe = Arc::new(Probe::default());
        let (driver, _) = failed_load_subject(&probe, DriverError::SeamUnavailable);
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        hook.event_type = kind;
        let mut admission = Admission(0);
        let result = driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(115)),
                &classes,
                &mut admission,
            ))
            .await;
        assert!(
            matches!(result, Err(DriverError::StopLoadFailure)),
            "{kind:?}"
        );
        assert_eq!(admission.0, 1, "{kind:?}");
        assert!(probe.trace().is_empty(), "{kind:?}");
    }
}

// hooks.py:385-386: a database timeout re-raises on every event, before the stop branch.
#[tokio::test]
async fn load_deadline_off_stop_is_not_a_continue() {
    let probe = Arc::new(Probe::default());
    let (driver, _) = failed_load_subject(&probe, DriverError::DeadlineExceeded);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::AfterAgent;
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(113)),
            &classes,
            &mut admission,
        ))
        .await;
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert_eq!(admission.0, 1);
    assert!(probe.trace().is_empty());
    assert!(!probe.variables().contains_key("fixture_seen"));
    assert!(driver.outcome_snapshot().is_empty());
}

#[tokio::test]
async fn load_deadline_on_stop_is_not_a_stop_refusal() {
    let probe = Arc::new(Probe::default());
    let (driver, _) = failed_load_subject(&probe, DriverError::DeadlineExceeded);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::Stop;
    let mut admission = Admission(0);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(114)),
            &classes,
            &mut admission,
        ))
        .await;
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert_eq!(admission.0, 1);
    assert!(probe.trace().is_empty());
    assert!(!probe.variables().contains_key("fixture_seen"));
    assert!(driver.outcome_snapshot().is_empty());
}

/// A store that records the claim inputs of every merge; its loads return `load`.
struct ClaimRecorder {
    load: Result<(), DriverError>,
    merges: Arc<std::sync::Mutex<Vec<ClaimMerge>>>,
}

impl DriverStore for ClaimRecorder {
    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(ready(self.load.clone().map(|()| Map::new())))
    }
    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        _changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        self.merges
            .lock()
            .expect("fixture merges")
            .push(claims.clone());
        Box::pin(ready(Ok(())))
    }
    fn audit<'a>(
        &'a self,
        _session_id: Uuid,
        _step: &'a str,
        _tool_name: &'a str,
        _rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(ready(()))
    }
}

/// A scripted lifecycle that reports the given changes and observed claim id, with no pass.
struct ClaimOutcome {
    changes: Map<String, Value>,
    observed: Option<String>,
}

impl DriverLifecycle for ClaimOutcome {
    fn run<'a>(
        &'a self,
        _context: LifecycleContext<'a>,
        _pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<gobby_workflows::engine::driver::DriverOutcome, DriverError>> {
        Box::pin(ready(Ok(gobby_workflows::engine::driver::DriverOutcome {
            response: Default::default(),
            eager_changes: self.changes.clone(),
            staged_effects: Default::default(),
            outcome: gobby_workflows::engine::pass::Outcome::ZeroMatch,
            audit_records: Vec::new(),
            observed_claim_task_id: self.observed.clone(),
        })))
    }
}

/// The claim inputs of each merge one event makes, in order.
async fn claim_merges(
    kind: HookEventType,
    load: Result<(), DriverError>,
    changes: Map<String, Value>,
    observed: Option<&str>,
) -> Vec<ClaimMerge> {
    let merges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver = subject_with_store(
        Vec::new(),
        Arc::new(Probe::default()),
        Arc::new(ClaimOutcome {
            changes,
            observed: observed.map(str::to_owned),
        }),
        ClaimRecorder {
            load,
            merges: merges.clone(),
        },
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = kind;
    let mut admission = Admission(0);
    driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(120)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("fixture claim event evaluates");
    merges.lock().expect("fixture merges").clone()
}

fn claim_note() -> Map<String, Value> {
    Map::from_iter([("fixture_claim_note".to_owned(), json!("set"))])
}

// hooks.py:849-851: the merge reconciles claims on session start and on a turn end
// (`_is_turn_end_event`, :75-77: AfterAgent and Stop), and on no other event.
#[tokio::test]
async fn merge_reconciles_claims_on_session_start_and_turn_end() {
    let kinds = [
        HookEventType::SessionStart,
        HookEventType::AfterAgent,
        HookEventType::Stop,
        HookEventType::SessionEnd,
        HookEventType::BeforeAgent,
        HookEventType::BeforeTool,
        HookEventType::AfterTool,
        HookEventType::SubagentStop,
        HookEventType::StopFailure,
        HookEventType::PreCompact,
    ];
    let mut observed = Vec::new();
    for kind in kinds {
        observed.push((kind, claim_merges(kind, Ok(()), claim_note(), None).await));
    }
    let expected: Vec<_> = kinds
        .into_iter()
        .map(|kind| {
            let reconcile = matches!(
                kind,
                HookEventType::SessionStart | HookEventType::AfterAgent | HookEventType::Stop
            );
            (
                kind,
                vec![ClaimMerge {
                    reconcile,
                    observed_claim_task_id: None,
                    binding: Some(step_binding(Uuid::from_u128(120))),
                    ..Default::default()
                }],
            )
        })
        .collect();
    assert_eq!(observed, expected);
}

// hooks.py:849: the merge carries the claim id the observer saw (observers.py:256).
#[tokio::test]
async fn merge_carries_the_observed_claim_task_id() {
    let merges = claim_merges(
        HookEventType::AfterTool,
        Ok(()),
        claim_note(),
        Some("fixture-claim-task"),
    )
    .await;
    assert_eq!(
        merges,
        vec![ClaimMerge {
            reconcile: false,
            observed_claim_task_id: Some("fixture-claim-task".into()),
            binding: Some(step_binding(Uuid::from_u128(120))),
            ..Default::default()
        }]
    );
}

// Born passing. hooks.py:844 merges only a non-empty change set, so an observed id or a turn
// end alone makes no merge call (state_manager.py:560-561); a failed load merges nothing
// (hooks.py:838).
#[tokio::test]
async fn born_passing_no_claim_merge_without_changes_or_after_a_failed_load() {
    let cases = [
        (
            "no changes, observed id",
            HookEventType::AfterTool,
            Ok(()),
            Map::new(),
        ),
        (
            "no changes, turn end",
            HookEventType::Stop,
            Ok(()),
            Map::new(),
        ),
        (
            "failed load",
            HookEventType::AfterAgent,
            Err(DriverError::SeamUnavailable),
            claim_note(),
        ),
    ];
    let mut observed = Vec::new();
    for (label, kind, load, changes) in cases {
        let merges = claim_merges(kind, load, changes, Some("fixture-claim-task")).await;
        observed.push((label, merges));
    }
    let expected: Vec<(&str, Vec<ClaimMerge>)> = vec![
        ("no changes, observed id", vec![]),
        ("no changes, turn end", vec![]),
        ("failed load", vec![]),
    ];
    assert_eq!(observed, expected);
}

/// How a node delivery's worktree-root probe tests its cwd.
#[derive(Clone, Copy)]
pub(crate) enum DirTest {
    /// The operation under test never reads the cwd's facts, so the one node answers here that
    /// the cwd is a directory.
    Here,
    /// The operation reads the cwd's facts itself: its fixture answers the probe's identical
    /// read, and the node gives that same answer when the operation asks again.
    Operation,
}

/// A node delivery's worktree-root probe, kept apart from the operation under test. The probe
/// tests that the cwd is a directory, then asks `git rev-parse --show-toplevel` there; the one
/// node answers that the cwd is outside any git worktree, so no worktree root is found. No
/// operation under test reads `--show-toplevel`. Every other read goes to `operation`.
pub(crate) struct OutsideWorktree<B> {
    operation: B,
    dir_test: DirTest,
    /// The node's answer about the cwd, given again when it is asked again.
    cwd_facts: Option<gobby_workflows::seams::CheckoutFacts>,
}

pub(crate) fn outside_worktree<B>(operation: B, dir_test: DirTest) -> Box<OutsideWorktree<B>> {
    Box::new(OutsideWorktree {
        operation,
        dir_test,
        cwd_facts: None,
    })
}

impl<B: gobby_workflows::seams::NodeCheckoutBackend> gobby_workflows::seams::NodeCheckoutBackend
    for OutsideWorktree<B>
{
    fn read(
        &mut self,
        machine_id: uuid::Uuid,
        request: gobby_workflows::seams::NodeRequest,
    ) -> Result<gobby_workflows::seams::NodeReply, gobby_workflows::seams::NodeReadError> {
        use gobby_workflows::seams::{
            CheckoutFacts, NodeGitResult, NodeReply, NodeRequest, PathFact, PathKind,
        };
        match request {
            NodeRequest::Git { args, .. } if args.iter().any(|arg| arg == "--show-toplevel") => {
                Ok(NodeReply::Git(NodeGitResult {
                    exit_code: Some(128),
                    timed_out: false,
                    stdout: Vec::new(),
                    stderr: "fatal: not a git repository (or any of the parent directories)".into(),
                    truncated: false,
                }))
            }
            NodeRequest::Files {
                cwd,
                paths,
                read_limit: None,
            } if paths == [cwd.clone()] => {
                if let Some(facts) = &self.cwd_facts {
                    return Ok(NodeReply::Files(facts.clone()));
                }
                let facts = match self.dir_test {
                    DirTest::Here => CheckoutFacts {
                        root: cwd.clone(),
                        project_id: String::new(),
                        home: "/synthetic/node/home".into(),
                        temp_dir: "/synthetic/node/tmp".into(),
                        files: vec![PathFact {
                            path: cwd.clone(),
                            resolved: cwd,
                            kind: PathKind::Dir,
                            checkout_root: None,
                            git_common_dir: None,
                            project_root: None,
                            project_id: None,
                            data: None,
                            truncated: false,
                        }],
                    },
                    DirTest::Operation => {
                        let request = NodeRequest::Files {
                            cwd,
                            paths,
                            read_limit: None,
                        };
                        match self.operation.read(machine_id, request)? {
                            NodeReply::Files(facts) => facts,
                            reply => return Ok(reply),
                        }
                    }
                };
                self.cwd_facts = Some(facts.clone());
                Ok(NodeReply::Files(facts))
            }
            request => self.operation.read(machine_id, request),
        }
    }
}

/// Declines the turn on its own, as a lifecycle override does, without running the rule pass.
struct UngatedBlock(Option<&'static str>);

impl DriverLifecycle for UngatedBlock {
    fn run<'a>(
        &'a self,
        _context: LifecycleContext<'a>,
        _pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            Ok(DriverOutcome {
                response: HookResponse {
                    decision: HookDecision::Block,
                    reason: self.0.map(str::to_owned),
                    ..Default::default()
                },
                eager_changes: Map::new(),
                staged_effects: Default::default(),
                outcome: Outcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

/// Runs the gated pass, then answers Allow anyway.
struct GatedThenAllow;

impl DriverLifecycle for GatedThenAllow {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let completed = pass
                .evaluate(
                    &[RuleTriggerEvent::BeforeTool],
                    &context.event.data,
                    context.variables,
                    &Map::new(),
                    PassMode::Full,
                )
                .await?;
            assert_eq!(completed.response.decision, HookDecision::Block);
            Ok(DriverOutcome {
                response: Default::default(),
                eager_changes: completed.eager_changes,
                staged_effects: Default::default(),
                outcome: completed.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

/// A probe whose persisted variables name the step, plus the given extras.
fn stepped_probe(extra: &[(&str, Value)]) -> Arc<Probe> {
    let probe = Arc::new(Probe::default());
    {
        let mut persisted = probe.persisted.lock().expect("fixture variables");
        persisted.insert("current_step".into(), json!("fixture-step"));
        for (key, value) in extra {
            persisted.insert((*key).to_owned(), value.clone());
        }
    }
    probe
}

#[tokio::test]
async fn final_block_without_gates_writes_one_row() {
    for (reason, name) in [
        (
            Some("Rule enforced by Gobby: [fixture-override]\nfixture stop"),
            "fixture-override",
        ),
        (Some("Synthetic final decline"), "rule-engine-block"),
        (None, "rule-engine-block"),
    ] {
        let probe = stepped_probe(&[]);
        let driver = subject(Vec::new(), probe.clone(), Arc::new(UngatedBlock(reason)));
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(
                &mut hook,
                Some(Uuid::from_u128(506)),
                &classes,
                &mut admission,
            ))
            .await
            .expect("completed ungated block");

        assert_eq!(outcome.response.decision, HookDecision::Block);
        assert_eq!(outcome.response.reason.as_deref(), reason);
        assert_eq!(
            *probe.block_audit.lock().expect("audit rows"),
            [(name.to_owned(), "fixture-step".to_owned())],
            "audit rows for {reason:?}"
        );
    }
}

#[tokio::test]
async fn gated_pass_that_ends_in_allow_writes_no_block_row() {
    let probe = stepped_probe(&[]);
    let driver = subject(
        vec![StoredRule {
            name: "fixture-block".into(),
            definition: Some(json!({
                "event": "before_tool", "mandatory": true,
                "effects": [{"type": "block", "reason": "Synthetic gate declined"}],
            })),
            ..note_row()
        }],
        probe.clone(),
        Arc::new(GatedThenAllow),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::BeforeTool;
    hook.data.insert("tool_name".into(), json!("Read"));
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(507)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("completed allow");

    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert!(probe.block_audit.lock().expect("audit rows").is_empty());
}

#[tokio::test]
async fn native_stop_override_after_a_tool_failure_writes_its_row() {
    let probe = stepped_probe(&[("tool_block_pending", json!(true))]);
    let driver = subject(
        Vec::new(),
        probe.clone(),
        Arc::new(lifecycle_rewrite::subject(
            lifecycle_rewrite::Seams::default(),
        )),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = HookEventType::Stop;
    let mut admission = Admission(0);
    let outcome = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(508)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("completed stop override");

    assert_eq!(outcome.response.decision, HookDecision::Block);
    let reason = outcome.response.reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("Rule enforced by Gobby: [tool-failure-recovery]"),
        "{reason:?}"
    );
    assert_eq!(
        *probe.block_audit.lock().expect("audit rows"),
        [(
            "tool-failure-recovery".to_owned(),
            "fixture-step".to_owned()
        )]
    );
}
