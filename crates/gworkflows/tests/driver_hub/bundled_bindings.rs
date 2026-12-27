//! Every bundled rule, delivered alone through the native driver on each hook event its
//! trigger maps to, evaluates without a condition or template error in every context a seat
//! reaches (#27173 criterion P3). The walk is generic (AGENTS.md rule 16): each rule's YAML is
//! read from the embedded catalog and built into its stored row by the installer's own chain,
//! then forced mandatory and stripped of `agent_scope` and `audience`, so every rule runs
//! whichever seat it targets. Triggers that no hook event delivers (task close, task land,
//! config patch authorization) go through other evaluators.
//!
//! The pass names a failed condition or template in its log: target `gobby.workflows.rules`,
//! message `rule condition failed` or `rule template failed`, fields `rule=` and `kind=`. It
//! traces `rule evaluated` when a selected rule's condition is about to run. A row the rule
//! cache refuses is warned on the same target as `rule <name>: <detail>`, and the walk counts
//! that as an error. A synthetic control rule proves the contract before the walk is trusted.
//!
//! Two exemptions exist, both only for a bound turn end delivered without its host, where
//! native keeps the conservative unknown, and each exempt delivery must still block. G1: a rule
//! whose `when` names a found-work fact may log a `kind=Binding` error. F6: a rule whose `when`
//! names a wait fact or helper may log a `kind=Binding` or `kind=Helper` condition error, plus
//! that same delivery's template error, raised when the fail-closed reason renders over the
//! unbound name. Neither exemption lowers the evaluated count or hides a rule never evaluated.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gobby_assets::BUNDLED;
use gobby_templates::rule_digest::resolve_sync_placeholders;
use gobby_templates::rule_normalization::{
    normalize_rule_yaml_entry, prepare_rule_definition_for_persist,
};
use gobby_workflows::condition::helpers::paths::PathHost;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverInput, PassProject, StopAnalysisHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;
use crate::stored_seat::StoredSeat;

/// The fixture `workspaces_root()`, lent with a session reader so the workspace helpers
/// answer (rule pass dispatch, engine/pass.rs:771-775).
const WORKSPACES: &str = "/fixture/home/.gobby/agents_workspaces";
const SESSION: Uuid = Uuid::from_u128(0x0c0_2717_0003);
const LOG_TARGET: &str = "gobby.workflows.rules";
const FAILED: [&str; 2] = ["rule condition failed", "rule template failed"];
const EVALUATED: &str = "rule evaluated";
/// The six found-work facts a bound turn end leaves unknown without a Stop analysis.
const FOUND_WORK_FACTS: [&str; 6] = [
    "found_work_shirk",
    "found_work_shirk_confirmed",
    "terminal_validation_failure",
    "terminal_validation_failure_commands",
    "unclaimed_found_work",
    "unclaimed_found_work_tasks",
];
/// The wait facts and helpers a bound turn end leaves unknown without its host (core.py:351-399).
/// Each underscored fact name contains its helper's name.
const WAIT_NAMES: [&str; 4] = [
    "has_active_agent_wait",
    "has_active_coordination_wait",
    "has_durable_stop_wait",
    "_active_coordination_wait_count",
];
/// The non-shell tools the walk's payloads name.
const PAYLOAD_TOOLS: [&str; 3] = ["Write", "Read", "Edit"];

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured log")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    fn lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().expect("captured log"))
            .lines()
            .filter(|line| line.contains(LOG_TARGET))
            .map(str::to_owned)
            .collect()
    }
}

/// One seat situation a rule is delivered in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Context {
    Plain,
    PlanMode,
    Spawned,
    /// A turn end with no session: the found-work facts take their defaults.
    UnboundTurnEnd,
    /// A bound turn end with no Stop analysis lent: the found-work facts stay unknown and
    /// fail closed (ruling addendum r1, A1).
    BoundTurnEndWithoutHost,
}

impl Context {
    fn variables(self) -> Value {
        match self {
            Self::PlanMode => json!({"plan_mode": true}),
            Self::Spawned => json!({"is_spawned_agent": true}),
            _ => json!({}),
        }
    }

    fn session(self) -> Option<Uuid> {
        (self != Self::UnboundTurnEnd).then_some(SESSION)
    }

    fn lends_stop_analysis(self) -> bool {
        self != Self::BoundTurnEndWithoutHost
    }
}

/// The hook deliveries a rule trigger maps to, each with a representative fixture payload.
fn deliveries(trigger: &str) -> Vec<(HookEventType, Value)> {
    let tools = || {
        [
            json!({"tool_name": "Bash", "tool_input": {"command": "date"}}),
            json!({
                "tool_name": "Write",
                "tool_input": {"file_path": "/fixture/checkout/note.md", "content": "fixture"},
            }),
            json!({"tool_name": "Read", "tool_input": {"file_path": "/fixture/checkout/note.md"}}),
            json!({
                "tool_name": "Edit",
                "tool_input": {
                    "file_path": "/fixture/checkout/note.md",
                    "old_string": "fixture",
                    "new_string": "fixture-edited",
                },
            }),
            json!({
                "tool_name": "mcp__fixture-proxy__call_tool",
                "tool_input": {
                    "server_name": "fixture-server",
                    "tool_name": "fixture_tool",
                    "arguments": {"fixture": true},
                },
            }),
        ]
    };
    match trigger {
        "before_tool" => tools().map(|data| (HookEventType::BeforeTool, data)).into(),
        "after_tool" => tools().map(|data| (HookEventType::AfterTool, data)).into(),
        "turn_end" => vec![
            (HookEventType::Stop, json!({})),
            (HookEventType::AfterAgent, json!({})),
        ],
        "turn_start" => vec![(HookEventType::BeforeAgent, json!({"prompt": "fixture"}))],
        "session_start" => vec![(HookEventType::SessionStart, json!({"source": "startup"}))],
        "pre_compact" => vec![(HookEventType::PreCompact, json!({"trigger": "auto"}))],
        _ => Vec::new(),
    }
}

fn contexts(trigger: &str) -> Vec<Context> {
    let mut contexts = vec![Context::Plain, Context::PlanMode, Context::Spawned];
    if trigger == "turn_end" {
        contexts.extend([Context::UnboundTurnEnd, Context::BoundTurnEndWithoutHost]);
    }
    contexts
}

/// One bundled rule and what the walk reads from its YAML text.
struct Bundled {
    label: String,
    trigger: String,
    /// Its `when` text names a found-work fact (G1).
    names_found_work: bool,
    /// Its `when` text names a wait fact or helper (F6).
    names_wait: bool,
    /// It declares a block effect, so a fail-closed condition must still block.
    blocks: bool,
    /// Why no walk payload can reach any of its effects, if none can.
    unreached: Option<&'static str>,
    row: StoredRule,
}

fn effects(body: &Map<String, Value>) -> Vec<Map<String, Value>> {
    match (body.get("effects"), body.get("effect")) {
        (Some(Value::Array(effects)), _) => effects
            .iter()
            .filter_map(|effect| effect.as_object().cloned())
            .collect(),
        (_, Some(Value::Object(effect))) => vec![effect.clone()],
        _ => Vec::new(),
    }
}

fn names(effect: &Map<String, Value>, key: &str) -> Vec<String> {
    effect
        .get(key)
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a walk payload reaches the effect: no tool filter, a named payload tool, or a shell
/// tool with no command pattern (the Bash payload's command is fixed). MCP filters name real
/// servers, which the fixture MCP payload never does.
fn reachable(effect: &Map<String, Value>) -> bool {
    let tools = names(effect, "tools");
    let mcp_tools = names(effect, "mcp_tools");
    if tools.is_empty() && mcp_tools.is_empty() {
        return true;
    }
    tools
        .iter()
        .any(|tool| PAYLOAD_TOOLS.contains(&tool.as_str()))
        || (tools.iter().any(|tool| tool.eq_ignore_ascii_case("bash"))
            && !effect.contains_key("command_pattern"))
}

fn unreached(trigger: &str, effects: &[Map<String, Value>]) -> Option<&'static str> {
    if deliveries(trigger).is_empty() {
        return Some("trigger without a hook delivery");
    }
    if effects.iter().any(reachable) {
        return None;
    }
    if effects
        .iter()
        .all(|effect| names(effect, "tools").is_empty())
    {
        Some("mcp_tools naming a real server")
    } else if effects
        .iter()
        .any(|effect| effect.contains_key("command_pattern"))
    {
        Some("shell command_pattern the fixed Bash payload does not select")
    } else {
        Some("tool class without a walk payload")
    }
}

/// A rule's stored body and priority, built as the installer builds them (`prepare_for_sync`,
/// gtpl sync/rules.rs:376-412): the row-column keys (description, enabled, priority, tags)
/// leave the body, a singular `effect` becomes `effects`, and sync placeholders resolve.
fn installed(
    label: &str,
    name: &str,
    entry: &Map<String, Value>,
    defaults: &Map<String, Value>,
) -> (Map<String, Value>, i32) {
    let normalized = normalize_rule_yaml_entry(entry, defaults)
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    let priority = normalized
        .metadata
        .get("priority")
        .and_then(Value::as_i64)
        .map_or(100, |priority| {
            i32::try_from(priority).unwrap_or_else(|error| panic!("{label}: {error}"))
        });
    let resolved = resolve_sync_placeholders(&Value::Object(normalized.body).to_string())
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    let body: Map<String, Value> =
        serde_json::from_str(&resolved).unwrap_or_else(|error| panic!("{label}: {error}"));
    let body = prepare_rule_definition_for_persist(name, body)
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    (body, priority)
}

/// Every bundled rule, read from the embedded catalog.
fn bundled_rules() -> Vec<Bundled> {
    let mut rules = Vec::new();
    for (path, bytes) in BUNDLED.under("workflows/rules") {
        if !path.ends_with(".yaml") || path.split('/').any(|part| part == "deprecated") {
            continue;
        }
        let doc: serde_yaml::Value =
            serde_yaml::from_slice(bytes).unwrap_or_else(|error| panic!("{path}: {error}"));
        let doc: Value =
            serde_json::to_value(doc).unwrap_or_else(|error| panic!("{path}: {error}"));
        let Some(entries) = doc.get("rules").and_then(Value::as_object) else {
            continue;
        };
        let defaults: Map<String, Value> = doc
            .get("group")
            .filter(|group| group.is_string())
            .map(|group| ("group".to_owned(), group.clone()))
            .into_iter()
            .collect();
        for (key, body) in entries {
            let label = format!("{path}:{key}");
            let entry = body.as_object().cloned().unwrap_or_default();
            let (mut definition, priority) = installed(&label, key, &entry, &defaults);
            definition.insert("mandatory".into(), json!(true));
            definition.remove("agent_scope");
            definition.remove("audience");
            let trigger = definition
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let when = definition
                .get("when")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let effects = effects(&definition);
            rules.push(Bundled {
                label,
                names_found_work: FOUND_WORK_FACTS.iter().any(|fact| when.contains(fact)),
                names_wait: WAIT_NAMES.iter().any(|name| when.contains(name)),
                blocks: effects
                    .iter()
                    .any(|effect| effect.get("type").and_then(Value::as_str) == Some("block")),
                unreached: unreached(&trigger, &effects),
                trigger,
                row: StoredRule {
                    name: key.clone(),
                    priority,
                    definition: Some(Value::Object(definition)),
                    ..note_row()
                },
            });
        }
    }
    rules
}

fn path_host() -> PathHost {
    PathHost {
        resolved_home: PathBuf::from("/fixture/home"),
        temp_roots: vec![PathBuf::from("/fixture/scratch")],
        workspaces_root: Some(PathBuf::from(WORKSPACES)),
        ..PathHost::default()
    }
}

/// What one delivery logged and answered.
struct Delivery {
    /// Failure lines, plus any driver error.
    failures: Vec<String>,
    evaluated: bool,
    blocked: bool,
}

/// Deliver one rule alone.
async fn deliver(
    rule: StoredRule,
    kind: HookEventType,
    data: &Value,
    context: Context,
) -> Delivery {
    deliver_with(rule, kind, data, context, &context.variables(), None).await
}

/// Deliver one rule alone over the given session variables and delivery cwd. The session reader
/// is the stored-seat fixture, lent through `DriverInput::session_queries` (engine/driver.rs:63-65).
async fn deliver_with(
    rule: StoredRule,
    kind: HookEventType,
    data: &Value,
    context: Context,
    variables: &Value,
    cwd: Option<&str>,
) -> Delivery {
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let probe = Arc::new(Probe::default());
    if let Some(variables) = variables.as_object() {
        probe
            .persisted
            .lock()
            .expect("fixture variables")
            .extend(variables.clone());
    }
    // The rule cache warns a refused row as `rule <name>: <detail>` (engine/compiled.rs:327).
    let refused = format!("rule {}: ", rule.name);
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    hook.data = data.as_object().cloned().unwrap_or_default();
    if let Some(cwd) = cwd {
        hook.cwd = Some(cwd.to_owned());
    }
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let mut seat = StoredSeat::operator();
    let input = DriverInput {
        project: PassProject::GlobalOnly,
        session_queries: Some(&mut seat),
        ..input(&mut hook, context.session(), &classes, &mut admission)
    };
    let reads = fixture_fact_reads(None, false);
    let stop = context.lends_stop_analysis().then_some(StopAnalysisHost {
        reads: &reads,
        project_path: None,
        execution_home: None,
        boot_at: OffsetDateTime::UNIX_EPOCH,
    });
    let host = path_host();
    let result = driver.evaluate_with_path_host(input, &host, stop).await;
    let lines = log.lines();
    let mut failures: Vec<String> = lines
        .iter()
        .filter(|line| {
            line.contains(&refused) || FAILED.iter().any(|message| line.contains(message))
        })
        .cloned()
        .collect();
    let blocked = match &result {
        Ok(outcome) => outcome.response.decision == HookDecision::Block,
        Err(error) => {
            failures.push(format!("driver error {error:?}"));
            false
        }
    };
    Delivery {
        failures,
        evaluated: lines.iter().any(|line| line.contains(EVALUATED)),
        blocked,
    }
}

/// The log contract the walk relies on: a failing synthetic condition is reported by name,
/// and its evaluation is traced.
#[tokio::test]
async fn a_failing_control_rule_reports_through_the_log_contract() {
    let control = StoredRule {
        name: "fixture-control-failure".into(),
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "tool_input.get('command').fixture_no_such_method()",
            "effects": [{"type": "block", "reason": "Fixture control matched"}],
        })),
        ..note_row()
    };
    let bash = json!({"tool_name": "Bash", "tool_input": {"command": "date"}});
    let delivery = deliver(control, HookEventType::BeforeTool, &bash, Context::Plain).await;
    assert!(
        delivery
            .failures
            .iter()
            .any(|line| line.contains("rule=fixture-control-failure") && line.contains("kind=")),
        "no `{LOG_TARGET}` failure line names the control rule: {:?}",
        delivery.failures
    );
    assert!(
        delivery.evaluated,
        "the control rule's evaluation is not traced"
    );
    assert!(
        delivery.blocked,
        "the failed control condition fails closed"
    );
}

/// The lent workspace reader still refuses: a synthetic write-scope rule, delivered as the walk
/// delivers, allows a write into the seat's own folder and blocks one into another session's
/// folder under the same root, each with no condition error.
#[tokio::test]
async fn the_lent_workspace_reader_refuses_a_write_outside_the_seat_folder() {
    let own = format!("{WORKSPACES}/fixture-project/fixture-definition/session-own");
    let variables = json!({"is_spawned_agent": true, "_agent_workspace_dir": own});
    let scope = StoredRule {
        name: "fixture-workspace-scope".into(),
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "agent_workspace_write_violation(event.data, tool_input, variables, None)",
            "effects": [{"type": "block", "reason": "Fixture workspace scope"}],
        })),
        ..note_row()
    };
    let write = |path: String| json!({"tool_name": "Write", "tool_input": {"file_path": path, "content": "fixture"}});
    let inside = write(format!("{own}/note.md"));
    let outside = write(format!(
        "{WORKSPACES}/fixture-project/fixture-definition/session-other/note.md"
    ));
    for (data, refused) in [(inside, false), (outside, true)] {
        let delivery = deliver_with(
            scope.clone(),
            HookEventType::BeforeTool,
            &data,
            Context::Spawned,
            &variables,
            None,
        )
        .await;
        assert!(delivery.evaluated, "the workspace rule was not evaluated");
        assert!(
            delivery.failures.is_empty(),
            "workspace rule failures: {:?}",
            delivery.failures
        );
        assert_eq!(delivery.blocked, refused, "{data}");
    }
}

/// A projectless delivery with no cwd has no project root, so a `./` write pattern is a
/// non-match with no condition error, as Python's `write_paths_match` answers False
/// (condition_helpers_paths.py:86-90): the negated form blocks and the plain form does not.
#[tokio::test]
async fn a_projectless_dot_pattern_is_a_non_match() {
    let write = json!({
        "tool_name": "Write",
        "tool_input": {"file_path": "/fixture/checkout/note.md", "content": "fixture"},
    });
    let call = "write_paths_match(event.data, tool_input, './note[.]md')";
    for (when, blocks) in [(format!("not {call}"), true), (call.to_owned(), false)] {
        let rule = StoredRule {
            name: "fixture-dot-pattern".into(),
            definition: Some(json!({
                "event": "before_tool",
                "mandatory": true,
                "when": when,
                "effects": [{"type": "block", "reason": "Fixture dot pattern"}],
            })),
            ..note_row()
        };
        let delivery = deliver(rule, HookEventType::BeforeTool, &write, Context::Plain).await;
        assert!(delivery.evaluated, "{when}: not evaluated");
        assert!(
            delivery.failures.is_empty(),
            "{when}: {:?}",
            delivery.failures
        );
        assert_eq!(delivery.blocked, blocks, "{when}");
    }
}

/// A projectless delivery whose trusted cwd is inside a checkout anchors a `./` write pattern at
/// `current_project_root` over that cwd, as Python's does (condition_helpers_paths.py:86-90,
/// _path_scope.py:125-139): `./docs/.*` matches `docs/a.md`, so the plain form blocks and the
/// negated form does not. The step-handler arm keeps no such anchor (#27173 fix list r4 addendum
/// c1679fcd); step_tools.rs proves that side.
#[tokio::test]
async fn a_projectless_dot_pattern_anchors_at_the_delivery_cwd_checkout() {
    let dir = tempfile::tempdir().expect("temporary checkout");
    let root = dir.path().canonicalize().expect("absolute checkout path");
    std::fs::create_dir(root.join(".gobby")).expect("marker directory");
    let marker = json!({"id": Uuid::new_v4().to_string()}).to_string();
    std::fs::write(root.join(".gobby/project.json"), marker).expect("project marker");
    let cwd = root.to_str().expect("UTF-8 checkout path");
    let write = json!({
        "tool_name": "Write",
        "tool_input": {"file_path": format!("{cwd}/docs/a.md"), "content": "fixture"},
    });
    let call = "write_paths_match(event.data, tool_input, './docs/.*')";
    for (when, blocks) in [(call.to_owned(), true), (format!("not {call}"), false)] {
        let rule = StoredRule {
            name: "fixture-dot-pattern".into(),
            definition: Some(json!({
                "event": "before_tool",
                "mandatory": true,
                "when": when,
                "effects": [{"type": "block", "reason": "Fixture dot pattern"}],
            })),
            ..note_row()
        };
        let context = Context::Plain;
        let delivery = deliver_with(
            rule,
            HookEventType::BeforeTool,
            &write,
            context,
            &context.variables(),
            Some(cwd),
        )
        .await;
        assert!(delivery.evaluated, "{when}: not evaluated");
        assert!(
            delivery.failures.is_empty(),
            "{when}: {:?}",
            delivery.failures
        );
        assert_eq!(delivery.blocked, blocks, "{when}");
    }
}

#[tokio::test]
async fn every_bundled_rule_evaluates_cleanly_in_every_context() {
    let rules = bundled_rules();
    assert!(!rules.is_empty(), "the embedded rule catalog is empty");
    let (mut delivered, mut evaluated, mut exempted) = (0usize, 0usize, 0usize);
    let mut exempted_rules = 0usize;
    let mut unreached: BTreeMap<&str, usize> = BTreeMap::new();
    let mut errors = Vec::new();
    for rule in &rules {
        let (mut rule_evaluated, mut rule_exempted) = (false, false);
        for (kind, data) in deliveries(&rule.trigger) {
            for context in contexts(&rule.trigger) {
                delivered += 1;
                let delivery = deliver(rule.row.clone(), kind, &data, context).await;
                if kind == HookEventType::AfterAgent && rule.trigger == "turn_end" {
                    if delivery.evaluated || delivery.blocked || !delivery.failures.is_empty() {
                        errors.push(format!(
                            "{} {kind:?} {context:?}: turn_end rule ran at a model boundary",
                            rule.label
                        ));
                    }
                    continue;
                }
                if delivery.evaluated {
                    evaluated += 1;
                    rule_evaluated = true;
                }
                // The two exemptions, both only in BoundTurnEndWithoutHost, and each exempt
                // delivery must still fail closed. G1: a found-work fact's Binding error. F6: a
                // wait fact's Binding or Helper condition error, and that same delivery's
                // template error from the fail-closed reason rendering over the unbound name.
                let bound = context == Context::BoundTurnEndWithoutHost;
                let wait_condition = |line: &str| {
                    bound
                        && rule.names_wait
                        && line.contains("rule condition failed")
                        && (line.contains("kind=Binding") || line.contains("kind=Helper"))
                };
                let wait_failed = delivery.failures.iter().any(|line| wait_condition(line));
                for line in &delivery.failures {
                    let found_work =
                        bound && rule.names_found_work && line.contains("kind=Binding");
                    let wait_template = wait_failed && line.contains("rule template failed");
                    if found_work || wait_condition(line) || wait_template {
                        exempted += 1;
                        rule_exempted = true;
                        if rule.blocks && !delivery.blocked {
                            errors.push(format!(
                                "{} {kind:?} {context:?}: an exempt error did not block: {line}",
                                rule.label
                            ));
                        }
                    } else {
                        errors.push(format!("{} {kind:?} {context:?}: {line}", rule.label));
                    }
                }
            }
        }
        exempted_rules += usize::from(rule_exempted);
        match rule.unreached {
            Some(kind) => *unreached.entry(kind).or_default() += 1,
            None if !rule_evaluated => {
                errors.push(format!("{}: reachable but never evaluated", rule.label));
            }
            None => {}
        }
    }
    println!(
        "bundled walk: {} rules, {delivered} (rule, event, context) triples delivered, \
         {evaluated} evaluated; {exempted} exempt lines (G1 found-work, F6 wait facts) over \
         {exempted_rules} rules, all in BoundTurnEndWithoutHost; unreached rules by kind: \
         {unreached:?}",
        rules.len()
    );
    assert!(evaluated > 0, "no delivered rule was evaluated");
    assert!(
        errors.is_empty(),
        "{} errors over {delivered} deliveries:\n{}",
        errors.len(),
        errors.join("\n")
    );
}
