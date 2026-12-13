use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::pass::CheckoutHelpers;
use gobby_workflows::event::HookDecision;
use serde_json::{Map, Value, json};

use super::lifecycle_rewrite::{
    DenialRecord, EnforcementDenial, EnforcementInput, ScriptedPasses, Seams, StepVerdict,
    ToolEnforcement, object, pass, proxy_hook, replay, run_before_tool, subject,
};

/// Admits at the agent level and answers each step check from a script.
struct ScriptedSteps {
    verdicts: Mutex<VecDeque<StepVerdict>>,
    reads: Mutex<Vec<Value>>,
    /// Whether each check was lent checkout helpers.
    lent: Mutex<Vec<bool>>,
}

impl ToolEnforcement for ScriptedSteps {
    fn agent<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn step<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async move {
            self.lent.lock().unwrap().push(checkout.is_some());
            self.reads.lock().unwrap().push(written(input.variables));
            self.verdicts
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(DriverError::InputUnavailable)
        })
    }
}

fn written(variables: &Map<String, Value>) -> Value {
    variables.get("fixture_write").cloned().unwrap_or_default()
}

fn verdict(write: &str, denied: bool) -> StepVerdict {
    StepVerdict {
        denial: denied.then(|| EnforcementDenial {
            rule_name: "fixture-step",
            reason: "Fixture step declines this tool".into(),
            record: DenialRecord::default(),
        }),
        changes: object(json!({"fixture_write": write})),
    }
}

/// The check of the original input and the check of the rewritten one each borrow the pass
/// runner's checkout helpers.
#[tokio::test]
async fn each_step_check_is_lent_the_checkout_helpers() {
    let steps = Arc::new(ScriptedSteps {
        verdicts: Mutex::new([verdict("first", false), verdict("second", false)].into()),
        reads: Mutex::default(),
        lent: Mutex::default(),
    });
    let lifecycle = subject(Seams {
        enforcement: steps.clone(),
        ..Seams::default()
    });
    let rewrite = object(json!({"command": "fixture rewritten"}));
    let mut passes = ScriptedPasses::new([
        pass(Some(rewrite), vec![proxy_hook()], Vec::new()),
        replay(Vec::new()),
    ]);
    run_before_tool(
        &lifecycle,
        json!({"tool_name": "Bash", "tool_input": {"command": "fixture original"}}),
        false,
        &mut passes,
    )
    .await
    .unwrap();
    assert_eq!(*steps.lent.lock().unwrap(), [true, true]);
}

/// enforcement_handlers.py:118-198 and enforcement_checks.py:605-631 write the session
/// variables in place, before the answer is known; core.py:764-781 repeats the check on the
/// rewritten input.
#[tokio::test]
async fn step_check_writes_reach_later_checks_rules_and_storage() {
    let mut actual = Vec::new();
    for (label, verdicts, rewrites) in [
        ("admitted", vec![verdict("first", false)], false),
        ("refused", vec![verdict("first", true)], false),
        (
            "admitted again after a rewrite",
            vec![verdict("first", false), verdict("second", false)],
            true,
        ),
        (
            "refused after a rewrite",
            vec![verdict("first", false), verdict("second", true)],
            true,
        ),
    ] {
        let steps = Arc::new(ScriptedSteps {
            verdicts: Mutex::new(verdicts.into()),
            reads: Mutex::default(),
            lent: Mutex::default(),
        });
        let lifecycle = subject(Seams {
            enforcement: steps.clone(),
            ..Seams::default()
        });
        let rewrite = rewrites.then(|| object(json!({"command": "fixture rewritten"})));
        let hooks = if rewrites {
            vec![proxy_hook()]
        } else {
            Vec::new()
        };
        let mut passes =
            ScriptedPasses::new([pass(rewrite, hooks, Vec::new()), replay(Vec::new())]);
        let outcome = run_before_tool(
            &lifecycle,
            json!({"tool_name": "Bash", "tool_input": {"command": "fixture original"}}),
            false,
            &mut passes,
        )
        .await
        .unwrap();
        actual.push((
            label,
            steps.reads.lock().unwrap().clone(),
            passes.variables.iter().map(written).collect::<Vec<_>>(),
            written(&outcome.eager_changes),
            outcome.response.decision == HookDecision::Block,
        ));
    }
    let null = Value::Null;
    assert_eq!(
        actual,
        [
            (
                "admitted",
                vec![null.clone()],
                vec![json!("first")],
                json!("first"),
                false,
            ),
            ("refused", vec![null.clone()], vec![], json!("first"), true),
            (
                "admitted again after a rewrite",
                vec![null.clone(), json!("first")],
                vec![json!("first"), json!("second")],
                json!("second"),
                false,
            ),
            (
                "refused after a rewrite",
                vec![null, json!("first")],
                vec![json!("first")],
                json!("second"),
                true,
            ),
        ]
    );
}
