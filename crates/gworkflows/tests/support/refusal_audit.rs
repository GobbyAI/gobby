use std::collections::VecDeque;
use std::future::ready;
use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use gobby_sessions::step_instances::{ActiveStepInstance, StepMetadata, StepWorkflowMetadata};
use gobby_workflows::engine::driver::{DriverError, RuleDriver};
use gobby_workflows::engine::lifecycle::ActiveStepRead;
use gobby_workflows::engine::pass::CheckoutHelpers;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::ProxyFixture;
use super::driver_cases::{
    Admission, BlockAuditRow, ClaimMerge, DriverLifecycle, DriverStore, Probe, input,
    subject_with_store,
};
use super::lifecycle_rewrite::{
    DenialRecord, EnforcementDenial, EnforcementInput, ProxyResult, ScriptedProxy, Seams,
    StepVerdict, ToolEnforcement, object, subject,
};
use super::observer_reads::event;

const SESSION: Uuid = Uuid::from_u128(540);

/// Answers the agent checks and the step checks from two scripts. A check past its script admits.
#[derive(Default)]
struct ScriptedChecks {
    agent: Mutex<VecDeque<Option<EnforcementDenial>>>,
    step: Mutex<VecDeque<StepVerdict>>,
}

impl ToolEnforcement for ScriptedChecks {
    fn agent<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        let answer = self.agent.lock().unwrap().pop_front().flatten();
        Box::pin(ready(Ok(answer)))
    }

    fn step<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        let answer = self.step.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(ready(Ok(answer)))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    session: Uuid,
    step: String,
    tool: String,
    rule: String,
    has_condition: bool,
    reason: String,
}

/// Answers every read with an instance on this step, or with no instance.
struct ActiveStep(Option<&'static str>);

impl ActiveStepRead for ActiveStep {
    fn read<'a>(
        &'a self,
        _session_id: Uuid,
        _session_variables: Option<&'a Map<String, Value>>,
    ) -> BoxFut<'a, Result<Option<ActiveStepInstance>, DriverError>> {
        let instance = self.0.map(|step| ActiveStepInstance {
            agent_name: "fixture-seat".into(),
            current_step: Some(step.into()),
            snapshot: StepWorkflowMetadata {
                steps: vec![StepMetadata {
                    name: step.into(),
                    description: None,
                    status_message: None,
                    idle: false,
                }],
                exit_condition: None,
            },
            installed: None,
        });
        Box::pin(ready(Ok(instance)))
    }
}

/// Loads the scripted variables and keeps each block row and each persisted change.
struct AuditLog {
    variables: Map<String, Value>,
    rows: Arc<Mutex<Vec<Row>>>,
    persisted: Arc<Mutex<Map<String, Value>>>,
}

impl DriverStore for AuditLog {
    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(ready(Ok(self.variables.clone())))
    }

    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        changes: &'a Map<String, Value>,
        _claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        self.persisted.lock().unwrap().extend(changes.clone());
        Box::pin(ready(Ok(())))
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.rows.lock().unwrap().extend(rows.iter().map(|row| Row {
            session: session_id,
            step: step.to_owned(),
            tool: tool_name.to_owned(),
            rule: row.rule_name.to_owned(),
            has_condition: row.condition.is_some(),
            reason: row.reason.to_owned(),
        }));
        Box::pin(ready(()))
    }
}

/// A before-tool call and what the checks answer.
struct Call {
    session: Option<Uuid>,
    tool: Value,
    variables: Value,
    /// Read only for a spawned agent.
    active_step: Option<&'static str>,
    agent: Vec<Option<EnforcementDenial>>,
    step: Vec<StepVerdict>,
    /// A proxy hook changes the input, so both checks run again.
    rewrites: bool,
}

impl Default for Call {
    fn default() -> Self {
        Self {
            session: Some(SESSION),
            tool: json!("Bash"),
            variables: json!({}),
            active_step: None,
            agent: Vec::new(),
            step: Vec::new(),
            rewrites: false,
        }
    }
}

impl Call {
    async fn run(self) -> (HookDecision, Vec<Row>) {
        let (decision, rows, _) = self.run_and_persist().await;
        (decision, rows)
    }

    async fn run_and_persist(self) -> (HookDecision, Vec<Row>, Map<String, Value>) {
        let checks = Arc::new(ScriptedChecks {
            agent: Mutex::new(self.agent.into()),
            step: Mutex::new(self.step.into()),
        });
        let rows = Arc::new(Mutex::new(Vec::new()));
        let persisted = Arc::new(Mutex::new(Map::new()));
        let lifecycle = subject(Seams {
            enforcement: checks.clone(),
            proxies: Arc::new(ScriptedProxy::new(ProxyResult::Changed(object(
                json!({"command": "fixture rewritten"}),
            )))),
            ..Seams::default()
        })
        .with_active_step_read(Arc::new(ActiveStep(self.active_step)));
        let lifecycle: Arc<dyn DriverLifecycle> = if self.rewrites {
            Arc::new(ProxyFixture(lifecycle))
        } else {
            Arc::new(lifecycle)
        };
        let driver = subject_with_store(
            Vec::new(),
            Arc::new(Probe::default()),
            lifecycle,
            AuditLog {
                variables: object(self.variables),
                rows: rows.clone(),
                persisted: persisted.clone(),
            },
        );
        let mut hook = event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            json!({"tool_name": self.tool, "tool_input": {"command": "fixture original"}}),
        );
        let classes = ToolClassPolicy::default();
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(&mut hook, self.session, &classes, &mut admission))
            .await
            .unwrap();
        // A second answer is read only when the checks ran again.
        assert_eq!(checks.agent.lock().unwrap().len(), 0, "agent answers left");
        assert_eq!(checks.step.lock().unwrap().len(), 0, "step answers left");
        let rows = rows.lock().unwrap().clone();
        let persisted = persisted.lock().unwrap().clone();
        (outcome.response.decision, rows, persisted)
    }
}

/// The text names something other than the rule, as a step refusal's text does.
fn refusal(rule_name: &'static str) -> EnforcementDenial {
    EnforcementDenial {
        rule_name,
        reason: format!("Rule enforced by Gobby: [fixture-text]\n{rule_name} declines"),
        record: DenialRecord::default(),
    }
}

fn refused(rule_name: &'static str, changes: Value) -> StepVerdict {
    StepVerdict {
        denial: Some(refusal(rule_name)),
        changes: object(changes),
    }
}

fn row(rule_name: &'static str, step: &str, tool: &str) -> Row {
    Row {
        session: SESSION,
        step: step.to_owned(),
        tool: tool.to_owned(),
        rule: rule_name.to_owned(),
        has_condition: false,
        reason: refusal(rule_name).reason,
    }
}

/// core.py:539-602 and evaluation.py:363-383: a refusal by the definition check, the agent check
/// or the step check leaves one block row under its own rule name, with no condition.
#[tokio::test]
async fn enforcement_refusal_leaves_one_block_row() {
    let mut actual = Vec::new();
    for call in [
        Call {
            agent: vec![Some(refusal("fixture-definition"))],
            ..Call::default()
        },
        Call {
            tool: json!("mcp__fixture-server__fixture_lookup"),
            variables: json!({"current_step": " draft "}),
            agent: vec![Some(refusal("fixture-agent"))],
            ..Call::default()
        },
        Call {
            tool: json!(""),
            variables: json!({"current_step": "draft"}),
            step: vec![refused("fixture-step", json!({}))],
            ..Call::default()
        },
        // The step check's own write is already in the variables the row reads.
        Call {
            variables: json!({"current_step": "draft"}),
            step: vec![refused("fixture-step", json!({"current_step": "review"}))],
            ..Call::default()
        },
    ] {
        actual.push(call.run().await);
    }
    assert_eq!(
        actual,
        [
            row("fixture-definition", "-", "Bash"),
            row("fixture-agent", "draft", "fixture-server:fixture_lookup"),
            row("fixture-step", "draft", "-"),
            row("fixture-step", "review", "Bash"),
        ]
        .map(|row| (HookDecision::Block, vec![row]))
    );
}

/// hooks.py:429-436 puts a spawned agent's active step, or an empty name, in the variables that
/// evaluation.py:377 reads. The row takes that step, and the stored one stays as it was.
#[tokio::test]
async fn spawned_agent_refusal_row_reads_the_projected_step() {
    let spawned = || json!({"is_spawned_agent": true, "current_step": "stale"});
    let mut actual = Vec::new();
    for call in [
        Call {
            variables: spawned(),
            active_step: Some("draft"),
            agent: vec![Some(refusal("fixture-agent"))],
            ..Call::default()
        },
        Call {
            variables: spawned(),
            active_step: Some("draft"),
            step: vec![refused("fixture-step", json!({}))],
            ..Call::default()
        },
        Call {
            variables: spawned(),
            agent: vec![Some(refusal("fixture-agent"))],
            ..Call::default()
        },
    ] {
        let (decision, rows, persisted) = call.run_and_persist().await;
        actual.push((decision, rows, persisted.get("current_step").cloned()));
    }
    assert_eq!(
        actual,
        [
            row("fixture-agent", "draft", "Bash"),
            row("fixture-step", "draft", "Bash"),
            row("fixture-agent", "-", "Bash"),
        ]
        .map(|row| (HookDecision::Block, vec![row], None))
    );
}

/// core.py:746-781: both checks run again on a changed input, and a refusal there is audited too.
#[tokio::test]
async fn enforcement_refusal_after_a_rewrite_leaves_one_block_row() {
    let mut actual = Vec::new();
    for call in [
        Call {
            agent: vec![None, Some(refusal("fixture-agent"))],
            rewrites: true,
            ..Call::default()
        },
        Call {
            step: vec![
                StepVerdict::default(),
                refused("fixture-step", json!({"current_step": "review"})),
            ],
            rewrites: true,
            ..Call::default()
        },
    ] {
        actual.push(call.run().await);
    }
    assert_eq!(
        actual,
        [
            row("fixture-agent", "-", "Bash"),
            row("fixture-step", "review", "Bash"),
        ]
        .map(|row| (HookDecision::Block, vec![row]))
    );
}

/// The row keeps the whole reason, as a rule's row does. Python cuts it to 4096 characters
/// (block_audit.py:15).
#[tokio::test]
async fn enforcement_refusal_row_keeps_the_whole_reason() {
    let long = "z".repeat(5_000);
    let (_, rows) = Call {
        agent: vec![Some(EnforcementDenial {
            reason: long.clone(),
            ..refusal("fixture-agent")
        })],
        ..Call::default()
    }
    .run()
    .await;
    let reasons: Vec<_> = rows.into_iter().map(|row| row.reason).collect();
    assert_eq!(reasons, [long]);
}

/// block_audit.py:46-49: a call with no session has no row, and neither has an admitted call.
#[tokio::test]
async fn admitted_calls_and_calls_without_a_session_leave_no_block_row() {
    let refused = Call {
        session: None,
        agent: vec![Some(refusal("fixture-agent"))],
        ..Call::default()
    };
    assert_eq!(refused.run().await, (HookDecision::Block, vec![]));
    let (decision, rows) = Call {
        agent: vec![None, None],
        step: vec![StepVerdict::default(), StepVerdict::default()],
        rewrites: true,
        ..Call::default()
    }
    .run()
    .await;
    assert_ne!(decision, HookDecision::Block);
    assert_eq!(rows, []);
}
