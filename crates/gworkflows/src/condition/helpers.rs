//! The closed helper inventory and the helpers bound so far. The inventory is the union of the
//! Python builders (`safe_evaluator.py`, `condition_helpers*.py`, `engine/templating.py`); a
//! name outside it is no helper.

pub(super) mod arguments;
pub(crate) use arguments::{call_argument_helper, has_argument_helper, is_tool_unlocked};
pub mod assistant_response;
pub mod credential_file;
pub mod definition_pins;
pub(crate) mod instruction_requirements;
pub(crate) mod instructions;
pub(crate) mod mcp_conditions;
pub mod message_delivery;
pub(crate) mod navigation;
pub mod paths;
pub mod posix_glob;
pub(crate) mod proxy_tools;
pub mod read_path_patterns;
pub mod read_targets;
pub mod seats;
pub(crate) mod selection_fence;
pub mod sessions;
pub mod spawn;
mod tasks;
pub(crate) mod time_windows;
pub(crate) mod tool_outcomes;
pub(crate) mod validation_wrapper;

pub use tasks::{call_task_helper, is_task_helper};

#[cfg(test)]
#[path = "helpers/tests.rs"]
mod tests;

use std::{path::PathBuf, sync::Arc};

use num_bigint::BigInt;
use serde_json::{Map, Value as Json};
use uuid::Uuid;

use super::regex_specs::{NativeCompiler, PatternCompiler};
use super::value::{Dict, Value, require_hashable, truthy};
use super::{Args, Cause, ConditionError, HelperError, deterministic};
use crate::engine::observers::mcp_skills::instruction_identity;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};
use paths::{Fault, FileIdentities, PathHost};
use sessions::{HelperQueries, Reads};

/// Every helper name a condition may call, sorted.
pub const INVENTORY: &[&str] = &[
    "agent_workspace_read_violation",
    "agent_workspace_write_dirs",
    "agent_workspace_write_violation",
    "all",
    "all_tasks_have_label",
    "any",
    "approval_command_word_expansion",
    "assistant_response_matches_any",
    "blocks_direct_provider_launch",
    "bool",
    "claimed_task_source_code_write",
    "claims_without_edit_target",
    "command_sets_environment",
    "context_instructions",
    "credential_file_access",
    "dev_pod_launch_refusal",
    "dict",
    "first_unloaded_instruction",
    "get_touched_file_paths",
    "git_mutating_mcp_call",
    "has_active_agent_wait",
    "has_active_coordination_wait",
    "has_durable_stop_wait",
    "has_open_tool_error",
    "has_pending_messages",
    "has_stop_signal",
    "int",
    "is_argumentless_proxy_tool",
    "is_current_plan_artifact",
    "is_discovery_tool",
    "is_message_delivery_tool",
    "is_operator_tool",
    "is_plan_file",
    "is_tool_unlocked",
    "is_validation_command",
    "isinstance",
    "len",
    "list",
    "mcp_called",
    "mcp_failed",
    "mcp_result_has",
    "mcp_result_is_null",
    "missing_claimed_task_extra_skills",
    "navigation_requires_index",
    "network_override_allowed",
    "normalize_path",
    "operator_session",
    "outstanding_monolith_paths",
    "paths_written_this_turn",
    "pending_message_count",
    "pending_selection_fence_calls",
    "plan_write_paths_allowed",
    "projected_definition_pins",
    "projected_monolith_paths",
    "remote_fetch_execution",
    "requires_task_for_any_touched_file",
    "schema_lease_key",
    "seat_readiness_completed",
    "send_keys_target_in_scope",
    "send_message_target_allowed",
    "session_composer_state",
    "session_declared_paths_cover",
    "session_has_capability",
    "session_refs_equal",
    "session_transcript_write",
    "shell_command_consumes_code_review",
    "shell_command_invokes_gcode",
    "shell_command_runs_ocr_review",
    "skill_fetch_batch_directive",
    "skill_fetch_directive",
    "skill_loaded",
    "spawn_capabilities_allowed",
    "spawn_target_allowed",
    "spawner_admitted",
    "str",
    "task_commit_project_path_allowlist_violation",
    "task_has_no_commits",
    "task_label_update_allowed",
    "task_mutation_requires_tasks_skill",
    "task_needs_human_review",
    "task_state_in",
    "task_type_in",
    "temp_scratchpad_write",
    "temp_write_admitted_dirs",
    "time_in_windows",
    "tool_call_failed",
    "tool_call_succeeded",
    "touches_claude_memory_path",
    "touches_docker_policy_path",
    "touches_ui_design_path",
    "wrapped_validation_command",
    "write_paths_match",
    "write_paths_within",
];

/// Whether `name` is in the closed inventory.
pub fn is_helper(name: &str) -> bool {
    INVENTORY.binary_search(&name).is_ok()
}

/// The module that owns a helper not bound yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnboundOwner {
    /// Transcript evidence.
    Evidence,
    /// Gates.
    Gates,
    /// Served by Python until its team binding.
    Dormant,
    /// No module dispatches it yet.
    Unwired,
}

impl UnboundOwner {
    fn reason(self) -> &'static str {
        match self {
            Self::Evidence => "helper owned by the transcript evidence module is not bound",
            Self::Gates => "helper owned by the gate module is not bound",
            Self::Dormant => "helper served by Python until its team binding",
            Self::Unwired => "helper has no dispatcher yet",
        }
    }
}

/// Helpers whose owning module is not bound yet; a call fails closed.
const UNBOUND: &[(&str, UnboundOwner)] = {
    use UnboundOwner::{Dormant, Gates, Unwired};
    &[
        ("dev_pod_launch_refusal", Dormant),
        ("outstanding_monolith_paths", Gates),
        ("projected_monolith_paths", Gates),
        ("remote_fetch_execution", Unwired),
    ]
};

/// Checks the exact instruction identity in its corresponding loaded ledger.
pub(crate) fn instruction_is_loaded<'a>(
    value: &str,
    variable: impl FnOnce(&str) -> Option<&'a Json>,
) -> bool {
    let Some((identity, reference)) = instruction_identity(value) else {
        return false;
    };
    let ledger = if reference {
        "loaded_skill_references"
    } else {
        "loaded_skills"
    };
    variable(ledger)
        .and_then(Json::as_array)
        .is_some_and(|loaded| {
            loaded
                .iter()
                .any(|entry| entry.as_str() == Some(identity.as_str()))
        })
}

/// Checks whether the requested instruction has been loaded in this pass.
pub fn skill_loaded(variables: &Map<String, Json>, args: &Args) -> Result<Value, HelperError> {
    let [name] = bind(args, &["name"])?;
    Ok(Value::Bool(text(&name).is_some_and(|name| {
        instruction_is_loaded(name, |key| variables.get(key))
    })))
}

/// Whether the wait named by `fact` holds. Python answers false for an absent fact; only a step
/// handler, which has no facts, does so here. A rule pass without the fact refuses.
pub(crate) fn wait_holds(
    facts: Option<&Map<String, Json>>,
    fact: &str,
    args: &Args,
) -> Result<Value, HelperError> {
    let [] = bind(args, &[])?;
    let holds = match facts {
        None => false,
        Some(facts) => {
            let fact = facts.get(fact).ok_or(HelperError::Exception)?;
            truthy(&Value::from_json(fact).map_err(|_| HelperError::Exception)?)
        }
    };
    Ok(Value::Bool(holds))
}

/// The owner of a helper not bound yet, or `None` when `name` is bound or no helper.
pub fn unbound_owner(name: &str) -> Option<UnboundOwner> {
    UNBOUND
        .iter()
        .find(|(unbound, _)| *unbound == name)
        .map(|(_, owner)| *owner)
}

/// The deterministic failure of a call to a helper whose owner is not bound, or `None` when
/// `name` is bound or no helper. Never a default answer.
pub fn unbound(name: &str) -> Option<ConditionError> {
    unbound_owner(name).map(|owner| deterministic(Cause::Helper, owner.reason()))
}

/// `assistant_response_matches_any(patterns, regex=False)` over the host's response text
/// ([`assistant_response::assistant_response_text`]): the first matched fragment, or `None`.
pub fn assistant_response_matches_any(response: &str, args: &Args) -> Result<Value, HelperError> {
    let regex_given =
        args.positional.len() > 1 || args.keywords.iter().any(|(name, _)| &**name == "regex");
    let [patterns, regex] = if regex_given {
        bind(args, &["patterns", "regex"])?
    } else {
        bind(args, &["patterns"]).map(|[patterns]| [patterns, Value::Bool(false)])?
    };
    let (Value::List(items) | Value::Tuple(items)) = &patterns else {
        return Ok(Value::None);
    };
    let patterns = items.iter().map(|item| match item {
        Value::Str(text) => assistant_response::Pattern::Text(text),
        _ => assistant_response::Pattern::Other,
    });
    // A contrastive find past its backtrack limit raises (D33), so the condition fails closed.
    let found =
        assistant_response::first_response_match(response, patterns, super::value::truthy(&regex))
            .map_err(|_| HelperError::Exception)?;
    Ok(found.map_or(Value::None, |found| Value::Str(Arc::from(found))))
}

/// Whether the rule pass dispatches this helper through its session reader.
pub fn is_session_helper(name: &str) -> bool {
    matches!(
        name,
        "has_pending_messages"
            | "has_stop_signal"
            | "is_message_delivery_tool"
            | "network_override_allowed"
            | "operator_session"
            | "pending_message_count"
            | "seat_readiness_completed"
            | "send_keys_target_in_scope"
            | "send_message_target_allowed"
            | "session_composer_state"
            | "session_declared_paths_cover"
            | "session_has_capability"
            | "session_refs_equal"
            | "spawn_capabilities_allowed"
            | "spawn_target_allowed"
            | "spawner_admitted"
    )
}

/// Call a bound session-backed helper; `None` when `name` is not one of them.
pub async fn call_session_helper(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    name: &str,
    args: &Args,
) -> Option<Result<Value, HelperError>> {
    let result = match name {
        "has_stop_signal" => match bind(args, &["session_id"]) {
            Ok([Value::None]) => Ok(Value::Bool(false)),
            Ok([Value::Str(session_id)]) => reads
                .queries()
                .has_pending_stop_signal(&session_id)
                .await
                .map(Value::Bool),
            Ok(_) => Err(HelperError::Exception),
            Err(error) => Err(error),
        },
        "has_pending_messages" => match bind(args, &["session_id"]) {
            Ok([session]) => {
                let session = uuid_candidate(&session);
                message_delivery::has_pending_messages(reads.queries(), &session)
                    .await
                    .map(Value::Bool)
            }
            Err(error) => Err(error),
        },
        "pending_message_count" => match bind(args, &["session_id"]) {
            Ok([session]) => {
                let session = uuid_candidate(&session);
                message_delivery::pending_message_count(reads.queries(), &session)
                    .await
                    .map(|count| Value::Int(BigInt::from(count)))
            }
            Err(error) => Err(error),
        },
        "is_message_delivery_tool" => {
            bind(args, &["tool_name"]).and_then(|[tool]| delivery_tool(&tool).map(Value::Bool))
        }
        "send_keys_target_in_scope" => match bind(args, &["caller_ref", "target_ref"]) {
            Ok([caller, target]) => {
                sessions::send_keys_target_in_scope(reads, text(&caller), text(&target))
                    .await
                    .map(Value::Bool)
            }
            Err(error) => Err(error),
        },
        "session_has_capability" => match bind(args, &["caller_id", "capability"]) {
            Ok([caller, capability]) => match (text(&caller), text(&capability)) {
                (Some(caller), Some(capability)) if message_delivery::is_session_uuid(caller) => {
                    sessions::session_has_capability(reads, caller, capability)
                        .await
                        .map(Value::Bool)
                }
                _ => Ok(Value::Bool(false)),
            },
            Err(error) => Err(error),
        },
        "session_declared_paths_cover" => match bind(args, &["caller_id", "paths"]) {
            Ok([caller, paths]) => match (text(&caller), string_list(&paths)) {
                (Some(caller), Some(paths)) if message_delivery::is_session_uuid(caller) => {
                    sessions::session_declared_paths_cover(reads, caller, &paths)
                        .await
                        .map(Value::Bool)
                }
                _ => Ok(Value::Bool(false)),
            },
            Err(error) => Err(error),
        },
        _ => return call_authority_helper(reads, name, args).await,
    };
    Some(result)
}

/// The identity, composer, readiness, spawn and messaging helpers
/// (`condition_helpers_sessions.py:543-621`).
async fn call_authority_helper(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    name: &str,
    args: &Args,
) -> Option<Result<Value, HelperError>> {
    let answer = |result: Result<bool, spawn::SpawnError>| {
        result.map(Value::Bool).map_err(HelperError::from)
    };
    Some(match name {
        "operator_session" => match bind(args, &["caller_id"]) {
            Ok([caller]) => answer(spawn::operator_session(reads, &caller).await),
            Err(error) => Err(error),
        },
        "network_override_allowed" => match bind(args, &["caller_ref"]) {
            Ok([caller]) => answer(spawn::network_override_allowed(reads, &caller).await),
            Err(error) => Err(error),
        },
        "send_message_target_allowed" => {
            match bind(args, &["caller_ref", "agent_type", "target"]) {
                Ok([caller, agent_type, target]) => answer(
                    spawn::send_message_target_allowed(reads, &caller, &agent_type, &target).await,
                ),
                Err(error) => Err(error),
            }
        }
        // `resume_session_id` serves only the unported manager resume, which admits more.
        "spawn_target_allowed" => match bind_with(
            args,
            &["caller_ref", "tool_name", "agent", "resume_session_id"],
            3,
        ) {
            Ok([caller, tool, agent, _resume]) => {
                answer(spawn::spawn_target_allowed(reads, &caller, &tool, &agent, None).await)
            }
            Err(error) => Err(error),
        },
        "spawn_capabilities_allowed" => match bind_with(
            args,
            &[
                "caller_id",
                "agent",
                "project_path",
                "parent_session_id",
                "authority_capability",
            ],
            2,
        ) {
            Ok([caller, agent, path, parent, authority]) => answer(
                spawn::spawn_capabilities_allowed(
                    reads, &caller, &agent, &path, &parent, &authority,
                )
                .await,
            ),
            Err(error) => Err(error),
        },
        "spawner_admitted" => match bind_with(
            args,
            &["caller_id", "agent", "project_path", "parent_session_id"],
            2,
        ) {
            Ok([caller, agent, path, parent]) => {
                answer(spawn::spawner_admitted(reads, &caller, &agent, &path, &parent).await)
            }
            Err(error) => Err(error),
        },
        "session_refs_equal" => match bind(args, &["caller_ref", "left_ref", "right_ref"]) {
            Ok([caller, left, right]) => seats::session_refs_equal(reads, &caller, &left, &right)
                .await
                .map(Value::Bool),
            Err(error) => Err(error),
        },
        "session_composer_state" => match bind(args, &["caller_ref", "target_ref"]) {
            Ok([caller, target]) => seats::session_composer_state(reads, &caller, &target)
                .await
                .map(|state| Value::Str(Arc::from(state))),
            Err(error) => Err(error),
        },
        "seat_readiness_completed" => match bind(args, &["caller_id", "output"]) {
            Ok([caller, output]) => seats::seat_readiness_completed(reads, &caller, &output)
                .await
                .map(Value::Bool),
            Err(error) => Err(error),
        },
        _ => return None,
    })
}

/// Whether the rule pass dispatches this helper through its PathHost.
pub fn is_path_helper(name: &str) -> bool {
    matches!(
        name,
        "agent_workspace_write_dirs"
            | "credential_file_access"
            | "is_current_plan_artifact"
            | "plan_write_paths_allowed"
            | "requires_task_for_any_touched_file"
            | "session_transcript_write"
            | "temp_scratchpad_write"
            | "temp_write_admitted_dirs"
            | "touches_docker_policy_path"
            | "write_paths_within"
    )
}

/// The path helpers (`PATH_CONDITION_HELPERS`) bound so far, reading through the delivery's
/// checkout. `None` for any other name.
pub fn call_path_helper<B: NodeCheckoutBackend, C: PatternCompiler>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    compiler: &mut C,
    name: &str,
    args: &Args,
) -> Option<Result<Value, HelperError>> {
    let event_tool = ["event_data", "tool_input"];
    let directories = |dirs: Vec<String>| {
        Value::List(
            dirs.into_iter()
                .map(|dir| Value::Str(Arc::from(dir)))
                .collect(),
        )
    };
    Some(match name {
        "is_current_plan_artifact" => paths::plan_write::current_artifact(host, args),
        "plan_write_paths_allowed" => paths::plan_write::allowed(reads, host, args),
        "credential_file_access" => bind(args, &event_tool).and_then(|[event, tool]| {
            credential_file::credential_file_access(reads, host, &event, &tool).map(Value::Bool)
        }),
        "touches_docker_policy_path" => bind(args, &event_tool)
            .map(|[event, tool]| Value::Bool(paths::touches_docker_policy_path(&event, &tool))),
        "write_paths_within" => {
            bind(args, &["event_data", "tool_input", "dirs"]).and_then(|[event, tool, dirs]| {
                paths::write_paths_within(reads, &event, &tool, &dirs).map(Value::Bool)
            })
        }
        CHECKOUT_WRITE_PATHS_MATCH => bind(args, &["event_data", "tool_input", "pattern"])
            .and_then(|[event, tool, pattern]| {
                paths::write_paths_match(reads, host, compiler, &event, &tool, &pattern)
                    .map(Value::Bool)
            }),
        "requires_task_for_any_touched_file" => {
            paths::task_requirement::requires_task_for_any_touched_file(reads, host, compiler, args)
        }
        "agent_workspace_write_dirs" => bind(args, &["variables"])
            .and_then(|[variables]| paths::agent_workspace_write_dirs(&variables))
            .map(directories),
        "temp_write_admitted_dirs" => bind(args, &["variables"])
            .and_then(|[variables]| paths::temp_write_admitted_dirs(&variables))
            .map(directories),
        "temp_scratchpad_write" => bind(args, &event_tool).and_then(|[event, tool]| {
            paths::temp_scratchpad_write(reads, host, &event, &tool).map(Value::Bool)
        }),
        "session_transcript_write" => bind(args, &event_tool).and_then(|[event, _tool]| {
            paths::session_transcript_write(reads, host, &event).map(Value::Bool)
        }),
        _ => return None,
    })
}

pub(crate) const CHECKOUT_WRITE_PATHS_MATCH: &str = "write_paths_match";

/// Bind the path matcher to the delivery's checkout and verified project, ignoring
/// cwd and project-path assertions in the rule-visible event data.
pub(crate) fn call_checkout_write_paths_match<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    project_id: Option<Uuid>,
    project_path: Option<&str>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [event, tool, pattern] = bind(args, &["event_data", "tool_input", "pattern"])?;
    let Value::Str(pattern_text) = &pattern else {
        return Err(HelperError::Exception);
    };
    let mut data = match event {
        Value::Dict(data) => data,
        _ => Dict::new(),
    };
    let project_path = match project_path
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
    {
        Some(root) => Some(root),
        None if pattern_text.starts_with("./") => {
            let project = project_id.ok_or(HelperError::Exception)?;
            Some(
                reads
                    .admitted_project_root(project)
                    .map_err(Fault::from)?
                    .ok_or(HelperError::Exception)?,
            )
        }
        None => None,
    };
    for (key, value) in [
        ("cwd", reads.delivery_cwd()),
        (
            "project_path",
            project_path.as_deref().and_then(std::path::Path::to_str),
        ),
    ] {
        data.insert(
            Value::Str(Arc::from(key)),
            value.map_or(Value::None, |value| Value::Str(Arc::from(value))),
        )
        .map_err(|_| HelperError::Exception)?;
    }
    let mut host = PathHost::default();
    if pattern_text.starts_with("~/") {
        host.resolved_home = reads
            .hub_home()
            .map_err(Fault::from)?
            .ok_or(HelperError::Exception)?;
    }
    paths::write_paths_match(
        reads,
        &host,
        &mut NativeCompiler,
        &Value::Dict(data),
        &tool,
        &pattern,
    )
    .map(Value::Bool)
}

/// Whether the rule pass dispatches this helper through its workspace readers.
pub fn is_workspace_helper(name: &str) -> bool {
    matches!(
        name,
        "agent_workspace_read_violation" | "agent_workspace_write_violation"
    )
}

/// The session-bound workspace helpers (`condition_helpers_sessions.py:608-619`); the write
/// form overrides the path registry's three-argument one. `None` for any other name.
pub async fn call_workspace_helper<B: NodeCheckoutBackend>(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    checkout: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    identities: &mut (dyn FileIdentities + Send),
    name: &str,
    args: &Args,
) -> Option<Result<Value, HelperError>> {
    let read = match name {
        "agent_workspace_read_violation" => true,
        "agent_workspace_write_violation" => false,
        _ => return None,
    };
    let bound = match bind(
        args,
        &["event_data", "tool_input", "variables", "caller_id"],
    ) {
        Ok(bound) => bound,
        Err(error) => return Some(Err(error)),
    };
    if read {
        return Some(
            paths::agent_workspace_read_violation(reads, checkout, host, identities, &bound)
                .await
                .map(Value::Bool),
        );
    }
    let [event, tool, variables, caller] = bound;
    let worktree = match assigned_task_worktree(reads, host, &caller).await {
        Ok(worktree) => worktree,
        Err(error) => return Some(Err(error)),
    };
    Some(
        paths::agent_workspace_write_violation(
            checkout,
            host,
            identities,
            &event,
            &tool,
            &variables,
            worktree.as_deref(),
        )
        .map(Value::Bool),
    )
}

/// `_assigned_workspace_checkout`: the caller's registered task checkout when it lies under
/// the workspaces root (`agent_workspaces.assigned_task_worktree`); `None` without a caller.
async fn assigned_task_worktree(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    host: &PathHost,
    caller: &Value,
) -> Result<Option<std::path::PathBuf>, HelperError> {
    let Some(caller) = text(caller).filter(|caller| !caller.is_empty()) else {
        return Ok(None);
    };
    let root = host.workspaces_root.as_deref().ok_or(HelperError::Seam)?;
    let checkout = reads.queries().assigned_run_checkout(caller).await?;
    Ok(checkout
        .map(std::path::PathBuf::from)
        .filter(|checkout| checkout.starts_with(root)))
}

/// Bind positional and keyword arguments to a lambda's parameters; a missing, repeated or
/// unknown argument is Python's `TypeError`.
fn bind<const N: usize>(args: &Args, params: &[&str; N]) -> Result<[Value; N], HelperError> {
    bind_with(args, params, N)
}

/// [`bind`] for a lambda whose parameters past the first `required` default to `None`.
fn bind_with<const N: usize>(
    args: &Args,
    params: &[&str; N],
    required: usize,
) -> Result<[Value; N], HelperError> {
    if args.positional.len() > N {
        return Err(HelperError::Exception);
    }
    let mut bound: [Option<Value>; N] = std::array::from_fn(|_| None);
    for (slot, value) in bound.iter_mut().zip(&args.positional) {
        *slot = Some(value.clone());
    }
    for (name, value) in &args.keywords {
        let index = params
            .iter()
            .position(|param| **param == **name)
            .ok_or(HelperError::Exception)?;
        if bound[index].replace(value.clone()).is_some() {
            return Err(HelperError::Exception);
        }
    }
    let mut values = Vec::with_capacity(N);
    for (index, slot) in bound.into_iter().enumerate() {
        values.push(match slot {
            Some(value) => value,
            None if index >= required => Value::None,
            None => return Err(HelperError::Exception),
        });
    }
    values.try_into().map_err(|_| HelperError::Exception)
}

fn text(value: &Value) -> Option<&str> {
    match value {
        Value::Str(text) => Some(&**text),
        _ => None,
    }
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::List(items) => items
            .iter()
            .map(|item| text(item).map(str::to_owned))
            .collect(),
        _ => None,
    }
}

/// `str(value)` for the values `uuid.UUID(str(value))` could accept; anything else reads as the
/// empty reference, which is not a UUID.
fn uuid_candidate(value: &Value) -> Arc<str> {
    match value {
        Value::Str(text) => text.clone(),
        Value::Int(int) => Arc::from(int.to_string()),
        _ => Arc::from(""),
    }
}

/// `tool_name in MESSAGE_DELIVERY_TOOLS if tool_name else False`: a falsy value is false and an
/// unhashable one raises.
fn delivery_tool(tool: &Value) -> Result<bool, HelperError> {
    if let Value::Str(name) = tool {
        return Ok(message_delivery::is_message_delivery_tool(Some(name)));
    }
    if truthy(tool) {
        require_hashable(tool).map_err(|_| HelperError::Exception)?;
    }
    Ok(false)
}
