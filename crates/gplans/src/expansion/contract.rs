use std::path::Path;

use serde_json::Value;

use crate::document::PlanManifestEntry;

/// Inputs from the captured plan bytes and parent task. Agent selection uses the
/// caller's installed registry snapshot.
pub struct ContractCompileInput<'a> {
    pub markdown: &'a str,
    pub plan_path: &'a Path,
    pub parent_task_id: &'a str,
    pub parent_title: &'a str,
    pub parent_description: &'a str,
    pub tdd_skills: &'a [String],
}

/// Build a compiled spec from an implementation plan and its task manifest.
pub fn compile_contract_spec(
    _input: ContractCompileInput<'_>,
    _select_agent: impl Fn(&PlanManifestEntry) -> Option<String>,
) -> Result<Value, String> {
    Ok(Value::Null)
}
