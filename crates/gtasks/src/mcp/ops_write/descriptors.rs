//! Python's recorded descriptors for the `gobby-tasks-ops` annotation writes
//! (`tasks_mcp_schema_<tool>` and `tasks_mcp_list_tools_gobby_tasks_ops`).

/// The `x-artifact-fields` map Python's artifact tools share (`tasks/_artifacts.py:36-43`).
macro_rules! artifact_fields {
    () => {
        r#"{"base_commit_sha":{"type":["string","null"]},"clone_id":{"type":["string","null"]},"clone_path":{"type":["string","null"]},"expansion_attempts":{"type":["integer","null"]},"expansion_run_id":{"type":["string","null"]},"integration_branch":{"type":["string","null"]},"integration_clone_id":{"type":["string","null"]},"integration_workspace_id":{"type":["string","null"]},"plan_enhancement_converged":{"type":["string","null"]},"plan_enhancement_rounds":{"type":["string","null"]},"plan_enhancement_rounds_completed":{"type":["string","null"]},"plan_file_hash":{"type":["string","null"]},"plan_file_path":{"type":["string","null"]},"target_branch":{"type":["string","null"]},"worktree_id":{"type":["string","null"]},"worktree_path":{"type":["string","null"]}}"#
    };
}

pub(super) const SET_AFFECTED_FILES_DESCRIPTION: &str =
    "Set affected files for a task. Replaces existing files for the given source.";
pub(super) const SET_AFFECTED_FILES_BRIEF: &str =
    "Set affected files for a task. Requires: task_id, files";
pub(super) const SET_AFFECTED_FILES_SCHEMA: &str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference: #N, path, or UUID"},"files":{"type":"array","items":{"type":"string"},"description":"List of file paths (relative to repo root)"},"source":{"type":"string","description":"Annotation source: 'expansion', 'manual' (default), or 'observed'","default":"manual","enum":["expansion","manual","observed"]}},"required":["task_id","files"]}"#;

pub(super) const SET_ARTIFACT_DESCRIPTION: &str =
    "Set one task artifact pointer field. Caller permissions are declared in policy.";
pub(super) const SET_ARTIFACT_BRIEF: &str =
    "Set one task artifact pointer field. Requires: task_id, field, value";
pub(super) const SET_ARTIFACT_SCHEMA: &str = concat!(
    r#"{"type":"object","x-artifact-fields":"#,
    artifact_fields!(),
    r#","properties":{"task_id":{"type":"string","description":"Task reference: #N, path, or UUID"},"field":{"type":"string","description":"Artifact field to set","enum":["base_commit_sha","clone_id","clone_path","expansion_attempts","expansion_run_id","integration_branch","integration_clone_id","integration_workspace_id","plan_enhancement_converged","plan_enhancement_rounds","plan_enhancement_rounds_completed","plan_file_hash","plan_file_path","target_branch","worktree_id","worktree_path"]},"value":{"description":"Artifact value; null clears the field","anyOf":[{"type":"string"},{"type":"integer"},{"type":"null"}]}},"required":["task_id","field","value"]}"#
);

pub(super) const SET_ARTIFACTS_ATOMIC_DESCRIPTION: &str = "Atomically set task artifact pointer fields. Constraint failures return structured errors for authorized task-artifact maintenance agents.";
pub(super) const SET_ARTIFACTS_ATOMIC_BRIEF: &str =
    "Atomically set task artifact pointer fields. Requires: task_id, fields";
pub(super) const SET_ARTIFACTS_ATOMIC_SCHEMA: &str = concat!(
    r#"{"type":"object","x-artifact-fields":"#,
    artifact_fields!(),
    r#","properties":{"task_id":{"type":"string","description":"Task reference: #N, path, or UUID"},"fields":{"type":"object","description":"Artifact fields to set atomically","properties":"#,
    artifact_fields!(),
    r#","additionalProperties":false}},"required":["task_id","fields"]}"#
);

pub(super) const CLEAR_ISOLATION_PAIR_DESCRIPTION: &str =
    "Clear the worktree or clone artifact pair for callers admitted by policy.";
pub(super) const CLEAR_ISOLATION_PAIR_BRIEF: &str = "Clear the worktree or clone artifact pair for callers admitted by policy. Requires: task_id, family";
pub(super) const CLEAR_ISOLATION_PAIR_SCHEMA: &str = concat!(
    r#"{"type":"object","x-artifact-fields":"#,
    artifact_fields!(),
    r#","properties":{"task_id":{"type":"string","description":"Task reference: #N, path, or UUID"},"family":{"type":"string","description":"Isolation artifact family to clear","enum":["worktree","clone"]}},"required":["task_id","family"]}"#
);

pub(super) const APPEND_DESCRIPTION_SECTION_DESCRIPTION: &str =
    "Append an idempotent markdown section to tasks.description for authorized callers.";
pub(super) const APPEND_DESCRIPTION_SECTION_BRIEF: &str =
    "Append an idempotent markdown section to tasks. Requires: task_id, heading, body";
pub(super) const APPEND_DESCRIPTION_SECTION_SCHEMA: &str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference: #N, path, or UUID"},"heading":{"type":"string","description":"Markdown heading text"},"body":{"type":"string","description":"Section body"}},"required":["task_id","heading","body"]}"#;
