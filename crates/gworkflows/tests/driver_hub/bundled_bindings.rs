//! Every bundled rule, delivered alone through the native driver on each hook event its
//! trigger maps to, evaluates without a condition or template error in every context a seat
//! reaches (#27173 criterion P3). The walk is generic (AGENTS.md rule 16): each rule's YAML is
//! read from the embedded catalog, forced enabled and mandatory, and stripped of `agent_scope`
//! and `audience`, so every rule runs whichever seat it targets. Triggers that no hook event
//! delivers (task close, task land, config patch authorization) go through other evaluators.
//!
//! The pass names a failed condition or template in its log: target `gobby.workflows.rules`,
//! message `rule condition failed` or `rule template failed`, fields `rule=` and `kind=`. It
//! traces `rule evaluated` when a selected rule's condition is about to run. A synthetic
//! control rule proves the contract before the walk is trusted.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gobby_assets::BUNDLED;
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
        for (key, body) in entries {
            let mut definition = body.as_object().cloned().unwrap_or_default();
            definition.insert("enabled".into(), json!(true));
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
                label: format!("{path}:{key}"),
                names_found_work: FOUND_WORK_FACTS.iter().any(|fact| when.contains(fact)),
                blocks: effects
                    .iter()
                    .any(|effect| effect.get("type").and_then(Value::as_str) == Some("block")),
                unreached: unreached(&trigger, &effects),
                trigger,
                row: StoredRule {
                    name: key.clone(),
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
    if let Some(variables) = context.variables().as_object() {
        probe
            .persisted
            .lock()
            .expect("fixture variables")
            .extend(variables.clone());
    }
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    hook.data = data.as_object().cloned().unwrap_or_default();
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let input = DriverInput {
        project: PassProject::GlobalOnly,
        ..input(&mut hook, context.session(), &classes, &mut admission)
    };
    let reads = fixture_fact_reads(None, false);
    let stop = context.lends_stop_analysis().then(|| StopAnalysisHost {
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
        .filter(|line| FAILED.iter().any(|message| line.contains(message)))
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
                if delivery.evaluated {
                    evaluated += 1;
                    rule_evaluated = true;
                }
                for line in delivery.failures {
                    // G1: the only exemption, and the delivery must still fail closed.
                    if context == Context::BoundTurnEndWithoutHost
                        && rule.names_found_work
                        && line.contains("kind=Binding")
                    {
                        exempted += 1;
                        rule_exempted = true;
                        if rule.blocks && !delivery.blocked {
                            errors.push(format!(
                                "{} {kind:?} {context:?}: an exempt Binding error did not block",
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
         {evaluated} evaluated; {exempted} exempt kind=Binding lines over {exempted_rules} \
         rules, all in BoundTurnEndWithoutHost; unreached rules by kind: {unreached:?}",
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
