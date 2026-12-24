//! Every bundled rule, delivered alone through the native driver on each hook event its
//! trigger maps to, evaluates without a condition or template error in every context a seat
//! reaches (#27173 criterion P3). The walk is generic (AGENTS.md rule 16): each rule's YAML is
//! read from the embedded catalog, forced enabled and mandatory, and stripped of `agent_scope`
//! and `audience`, so every rule runs whichever seat it targets. Triggers that no hook event
//! delivers (task close, task land, config patch authorization) go through other evaluators.
//!
//! The pass names a failed condition or template in its log: target `gobby.workflows.rules`,
//! message `rule condition failed` or `rule template failed`, fields `rule=` and `kind=`. A
//! synthetic control rule proves the contract before the walk is trusted.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gobby_assets::BUNDLED;
use gobby_workflows::condition::helpers::paths::PathHost;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverInput, PassProject, StopAnalysisHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;

const SESSION: Uuid = Uuid::from_u128(0x0c0_2717_0003);
const LOG_TARGET: &str = "gobby.workflows.rules";
const FAILED: [&str; 2] = ["rule condition failed", "rule template failed"];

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
    /// The lines that report a failed condition or template.
    fn failures(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().expect("captured log"))
            .lines()
            .filter(|line| line.contains(LOG_TARGET) && FAILED.iter().any(|m| line.contains(m)))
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
    /// fail closed (ruling addendum r1, A1), so only that error kind is expected here.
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

    fn expects(self, line: &str) -> bool {
        self == Self::BoundTurnEndWithoutHost && line.contains("kind=UnknownName")
    }
}

/// The hook deliveries a rule trigger maps to, each with a representative payload.
fn deliveries(trigger: &str) -> Vec<(HookEventType, Value)> {
    let bash = json!({"tool_name": "Bash", "tool_input": {"command": "date"}});
    let write = json!({
        "tool_name": "Write",
        "tool_input": {"file_path": "/fixture/checkout/note.md", "content": "fixture"},
    });
    match trigger {
        "before_tool" => vec![
            (HookEventType::BeforeTool, bash),
            (HookEventType::BeforeTool, write),
        ],
        "after_tool" => vec![
            (HookEventType::AfterTool, bash),
            (HookEventType::AfterTool, write),
        ],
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

/// Every bundled rule as (file, rule key, trigger, stored row).
fn bundled_rules() -> Vec<(String, String, String, StoredRule)> {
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
            let row = StoredRule {
                name: key.clone(),
                definition: Some(Value::Object(definition)),
                ..note_row()
            };
            rules.push((path.to_string(), key.clone(), trigger, row));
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

/// Deliver one rule and return the failure lines its pass logged, plus any driver error.
async fn deliver(
    rule: StoredRule,
    kind: HookEventType,
    data: &Value,
    context: Context,
) -> Vec<String> {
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
    let mut failures = log.failures();
    if let Err(error) = result {
        failures.push(format!("driver error {error:?}"));
    }
    failures
}

/// The log contract the walk relies on: a failing synthetic condition is reported by name.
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
    let failures = deliver(control, HookEventType::BeforeTool, &bash, Context::Plain).await;
    assert!(
        failures
            .iter()
            .any(|line| line.contains("rule=fixture-control-failure") && line.contains("kind=")),
        "no `{LOG_TARGET}` failure line names the control rule: {failures:?}"
    );
}

#[tokio::test]
async fn every_bundled_rule_evaluates_cleanly_in_every_context() {
    let rules = bundled_rules();
    assert!(!rules.is_empty(), "the embedded rule catalog is empty");
    let mut delivered = 0usize;
    let mut errors = Vec::new();
    for (path, key, trigger, row) in rules {
        for (kind, data) in deliveries(&trigger) {
            for context in contexts(&trigger) {
                delivered += 1;
                for line in deliver(row.clone(), kind, &data, context).await {
                    if !context.expects(&line) {
                        errors.push(format!("{path}:{key} {kind:?} {context:?}: {line}"));
                    }
                }
            }
        }
    }
    assert!(delivered > 0, "no bundled rule maps to a hook event");
    assert!(
        errors.is_empty(),
        "{} of {delivered} deliveries logged errors:\n{}",
        errors.len(),
        errors.join("\n")
    );
}
