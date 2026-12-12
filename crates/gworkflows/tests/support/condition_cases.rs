use gobby_assets::BUNDLED;
use gobby_templates::agent_model::check_yaml;
use gobby_workflows::condition::Condition;
use gobby_workflows::definitions::RuleTriggerEvent;
use gobby_workflows::engine::compiled::{condition_functions, rule_functions};

pub trait ConditionCompiler {
    fn compile(&mut self, source: &str) -> Result<(), String>;
    fn compile_rule(&mut self, event: RuleTriggerEvent, source: &str) -> Result<(), String>;
    fn count(&self) -> usize;
}

pub fn subject() -> impl ConditionCompiler {
    EngineConditions { count: 0 }
}

/// The rule pass's condition compiler, counting every invocation.
struct EngineConditions {
    count: usize,
}

impl ConditionCompiler for EngineConditions {
    fn compile(&mut self, source: &str) -> Result<(), String> {
        self.count += 1;
        Condition::prepare(source, &rule_functions)
            .map(drop)
            .map_err(|error| format!("{error:?}"))
    }

    fn compile_rule(&mut self, event: RuleTriggerEvent, source: &str) -> Result<(), String> {
        self.count += 1;
        Condition::prepare(source, &condition_functions(event))
            .map(drop)
            .map_err(|error| format!("{error:?}"))
    }

    fn count(&self) -> usize {
        self.count
    }
}

pub fn bundled_agent_conditions() -> Vec<(String, String)> {
    let mut conditions = Vec::new();
    for (path, bytes) in BUNDLED.under("workflows/agents") {
        if !path.ends_with(".yaml") {
            continue;
        }
        let text = std::str::from_utf8(bytes).expect("agent YAML is UTF-8");
        let agent = check_yaml(text).unwrap_or_else(|error| panic!("{path}: {error:?}"));
        let workflow = &agent.normalized()["step_workflow"];
        if let Some(source) = workflow["exit_condition"].as_str() {
            conditions.push((
                format!("{path}:step_workflow.exit_condition"),
                source.to_owned(),
            ));
        }
        if let Some(steps) = workflow["steps"].as_array() {
            for (step_index, step) in steps.iter().enumerate() {
                if let Some(transitions) = step["transitions"].as_array() {
                    for (index, transition) in transitions.iter().enumerate() {
                        if let Some(source) = transition["when"].as_str() {
                            conditions.push((format!("{path}:step_workflow.steps[{step_index}].transitions[{index}].when"), source.to_owned()));
                        }
                    }
                }
            }
        }
    }
    conditions
}
