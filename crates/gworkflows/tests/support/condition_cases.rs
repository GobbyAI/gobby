use gobby_assets::BUNDLED;
use gobby_templates::agent_model::check_yaml;

pub trait ConditionCompiler {
    fn compile(&mut self, source: &str) -> Result<(), String>;
    fn count(&self) -> usize;
}

pub fn subject() -> impl ConditionCompiler {
    NoConditions
}

struct NoConditions;

impl ConditionCompiler for NoConditions {
    fn compile(&mut self, _source: &str) -> Result<(), String> {
        Ok(())
    }

    fn count(&self) -> usize {
        0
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
