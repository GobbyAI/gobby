//! Dispatch condition helpers that use only their evaluated arguments.

mod command_guards;
mod discovery;
mod mcp_mutation;
mod shell_review;

use gobby_runtime::classifier::classify_validation_command;

pub(crate) use discovery::is_tool_unlocked;

use super::{bind, instruction_requirements, paths, remote_fetch};
use crate::condition::value::{Value, str_value};
use crate::condition::{Args, HelperError};

pub(crate) fn call_argument_helper(name: &str, args: &Args) -> Option<Result<Value, HelperError>> {
    argument_helper(name).map(|helper| helper(args))
}

pub(crate) fn has_argument_helper(name: &str) -> bool {
    argument_helper(name).is_some()
}

type ArgumentHelper = fn(&Args) -> Result<Value, HelperError>;

fn argument_helper(name: &str) -> Option<ArgumentHelper> {
    let helper: ArgumentHelper = match name {
        "approval_command_word_expansion" => command_guards::word_expansion,
        "blocks_direct_provider_launch" => command_guards::provider_launch,
        "claimed_task_source_code_write" => paths::claimed_task_source_code_write,
        "claims_without_edit_target" => claims_without_edit_target,
        "command_sets_environment" => command_guards::environment,
        "get_touched_file_paths" => paths::get_touched_file_paths,
        "git_mutating_mcp_call" => mcp_mutation::git_mutating_mcp_call,
        "is_argumentless_proxy_tool" => discovery::is_argumentless_proxy_tool,
        "is_discovery_tool" => discovery::is_discovery_tool,
        "is_plan_file" => paths::is_plan_file,
        "is_validation_command" => is_validation_command,
        "normalize_path" => paths::normalize_path,
        "remote_fetch_execution" => remote_fetch::evaluate,
        "schema_lease_key" => discovery::schema_lease_key,
        "skill_fetch_batch_directive" => instruction_requirements::batch_directive,
        "skill_fetch_directive" => instruction_requirements::single_directive,
        "task_commit_project_path_allowlist_violation" => {
            paths::task_commit_project_path_allowlist_violation
        }
        "task_mutation_requires_tasks_skill" => mcp_mutation::task_mutation_requires_tasks_skill,
        "touches_claude_memory_path" => {
            |args| paths::touches_path(args, paths::is_claude_memory_path)
        }
        "touches_ui_design_path" => |args| paths::touches_path(args, paths::is_ui_design_path),
        "shell_command_consumes_code_review" => {
            |args| shell_review::evaluate(args, shell_review::git)
        }
        "shell_command_invokes_gcode" => |args| shell_review::evaluate(args, shell_review::gcode),
        "shell_command_runs_ocr_review" => |args| shell_review::evaluate(args, shell_review::ocr),
        _ => return None,
    };
    Some(helper)
}

fn claims_without_edit_target(args: &Args) -> Result<Value, HelperError> {
    let [variables] = bind(args, &["variables"])?;
    let Value::Dict(variables) = variables else {
        return Err(HelperError::Exception);
    };
    let get = |name: &str| {
        variables
            .get(&Value::Str(name.into()))
            .map_err(|_| HelperError::Exception)
    };
    let Some(Value::Dict(claims)) = get("claimed_tasks")? else {
        return Ok(Value::Bool(false));
    };
    if let Some(Value::Str(active)) = get("active_task_id")? {
        for (id, _) in claims.iter() {
            if str_value(id).map_err(|_| HelperError::Exception)? == active.as_ref() {
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(!claims.is_empty()))
}

fn is_validation_command(args: &Args) -> Result<Value, HelperError> {
    let [command] = bind(args, &["command"])?;
    Ok(Value::Bool(matches!(
        command,
        Value::Str(command) if classify_validation_command(&command, None).is_some()
    )))
}
