//! Dispatch condition helpers that use only their evaluated arguments.

mod discovery;
mod mcp_mutation;
mod shell_review;

use super::paths;
use crate::condition::value::Value;
use crate::condition::{Args, HelperError};

pub(crate) fn call_argument_helper(name: &str, args: &Args) -> Option<Result<Value, HelperError>> {
    let result = match name {
        "claimed_task_source_code_write" => paths::claimed_task_source_code_write(args),
        "get_touched_file_paths" => paths::get_touched_file_paths(args),
        "git_mutating_mcp_call" => mcp_mutation::git_mutating_mcp_call(args),
        "is_argumentless_proxy_tool" => discovery::is_argumentless_proxy_tool(args),
        "is_discovery_tool" => discovery::is_discovery_tool(args),
        "is_plan_file" => paths::is_plan_file(args),
        "normalize_path" => paths::normalize_path(args),
        "schema_lease_key" => discovery::schema_lease_key(args),
        "task_commit_project_path_allowlist_violation" => {
            paths::task_commit_project_path_allowlist_violation(args)
        }
        "task_mutation_requires_tasks_skill" => {
            mcp_mutation::task_mutation_requires_tasks_skill(args)
        }
        "touches_claude_memory_path" => paths::touches_path(args, paths::is_claude_memory_path),
        "touches_ui_design_path" => paths::touches_path(args, paths::is_ui_design_path),
        "shell_command_consumes_code_review" => shell_review::evaluate(args, shell_review::git),
        "shell_command_invokes_gcode" => shell_review::evaluate(args, shell_review::gcode),
        "shell_command_runs_ocr_review" => shell_review::evaluate(args, shell_review::ocr),
        _ => return None,
    };
    Some(result)
}
