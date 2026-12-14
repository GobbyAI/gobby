// RULE-1H helper ownership ratchet. Remove a row only when its owning
// commit binds the helper; the deferred table must be empty by commit 13.
// Inventory: safe_evaluator.py:428-447,478-828;
// condition_helpers_sessions.py:543-621; engine/templating.py:51-102.

const PYTHON_HELPERS: &[&str] = &[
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Evidence,
    Gates,
    Ag5,
    Unwired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unbound(Owner),
}

// Each row records the helper's Python source and its port commit.
const DEFERRED: &[(&str, u8, Owner)] = &[
    // Gates: safe_evaluator.py:700-713,728-732.
    ("projected_monolith_paths", 13, Owner::Gates),
    ("outstanding_monolith_paths", 13, Owner::Gates),
];

// AG-5 owns the dormant pod binding; it is not part of the commit 13 ratchet.
// condition_helpers_pods.py:19-73; condition_helpers_sessions.py:543-621.
const DORMANT: &[&str] = &["dev_pod_launch_refusal"];

// No module dispatches these yet. Remove a name only when its dispatcher lands.
// safe_evaluator.py:428-447,535-726,790-828; engine/templating.py:62-101.
const UNWIRED: &[&str] = &["remote_fetch_execution"];

// Rule-pass dispatch awaits the caller's PathHost and existing CheckoutReads.
const PATH_DISPATCH_PENDING: &[&str] = &[
    "agent_workspace_write_dirs",
    "credential_file_access",
    "is_current_plan_artifact",
    "plan_write_paths_allowed",
    "requires_task_for_any_touched_file",
    "session_transcript_write",
    "temp_scratchpad_write",
    "temp_write_admitted_dirs",
    "touches_docker_policy_path",
    "write_paths_within",
];

// Workspace dispatch needs HelperQueries, PathHost, FileIdentities and CheckoutReads.
const WORKSPACE_DISPATCH_PENDING: &[&str] = &[
    "agent_workspace_read_violation",
    "agent_workspace_write_violation",
];

// Session and authority dispatch awaits a per-pass HelperQueries reader.
const SESSION_DISPATCH_PENDING: &[&str] = &[
    "has_pending_messages",
    "has_stop_signal",
    "is_message_delivery_tool",
    "network_override_allowed",
    "operator_session",
    "pending_message_count",
    "seat_readiness_completed",
    "send_keys_target_in_scope",
    "send_message_target_allowed",
    "session_composer_state",
    "session_declared_paths_cover",
    "session_has_capability",
    "session_refs_equal",
    "spawn_capabilities_allowed",
    "spawn_target_allowed",
    "spawner_admitted",
];

// Task lookup dispatch awaits per-pass TaskQueries.
const TASK_DISPATCH_PENDING: &[&str] = &[
    "all_tasks_have_label",
    "task_has_no_commits",
    "task_label_update_allowed",
    "task_needs_human_review",
    "task_state_in",
    "task_type_in",
];

// Names that are answered: the language's builtins, the helper dispatchers, and
// `is_operator_tool`, which the RULE-1B rule pass answers itself.
const ANSWERED: &[&str] = &[
    "all",
    "any",
    "approval_command_word_expansion",
    "assistant_response_matches_any",
    "blocks_direct_provider_launch",
    "bool",
    "claimed_task_source_code_write",
    "claims_without_edit_target",
    "command_sets_environment",
    "context_instructions",
    "dict",
    "first_unloaded_instruction",
    "get_touched_file_paths",
    "git_mutating_mcp_call",
    "has_active_agent_wait",
    "has_active_coordination_wait",
    "has_durable_stop_wait",
    "has_open_tool_error",
    "int",
    "is_argumentless_proxy_tool",
    "is_discovery_tool",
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
    "normalize_path",
    "paths_written_this_turn",
    "pending_selection_fence_calls",
    "projected_definition_pins",
    "schema_lease_key",
    "shell_command_consumes_code_review",
    "shell_command_invokes_gcode",
    "shell_command_runs_ocr_review",
    "skill_fetch_batch_directive",
    "skill_fetch_directive",
    "skill_loaded",
    "str",
    "task_commit_project_path_allowlist_violation",
    "task_mutation_requires_tasks_skill",
    "time_in_windows",
    "tool_call_failed",
    "tool_call_succeeded",
    "touches_claude_memory_path",
    "touches_ui_design_path",
    "wrapped_validation_command",
    "write_paths_match",
];

// Green binds this driver to the production unbound-owner check, preserving
// the error's deterministic cause and owner rather than a false/zero value.
fn unbound(name: &str) -> Option<Failure> {
    use gobby_workflows::condition::helpers::{UnboundOwner, unbound_owner};
    let owner = unbound_owner(name)?;
    assert!(
        gobby_workflows::condition::helpers::unbound(name).is_some(),
        "{name}: owner without a fail-closed error",
    );
    let owner = match owner {
        UnboundOwner::Evidence => Owner::Evidence,
        UnboundOwner::Gates => Owner::Gates,
        UnboundOwner::Dormant => Owner::Ag5,
        UnboundOwner::Unwired => Owner::Unwired,
    };
    Some(Failure::Unbound(owner))
}

#[test]
fn deferred_helpers_fail_closed_with_owner() {
    for &(name, commit, owner) in DEFERRED {
        assert!(
            PYTHON_HELPERS.contains(&name),
            "unknown inventory name: {name}"
        );
        assert_eq!(
            unbound(name),
            Some(Failure::Unbound(owner)),
            "{name}: owned by commit {commit}",
        );
    }
}

#[test]
fn dormant_helpers_fail_closed_separately() {
    for &name in DORMANT {
        assert!(
            PYTHON_HELPERS.contains(&name),
            "unknown inventory name: {name}"
        );
        assert_eq!(
            unbound(name),
            Some(Failure::Unbound(Owner::Ag5)),
            "{name}: dormant until AG-5",
        );
    }
}

#[test]
fn unwired_helpers_fail_closed() {
    let open: Vec<&str> = UNWIRED
        .iter()
        .copied()
        .filter(|name| unbound(name) != Some(Failure::Unbound(Owner::Unwired)))
        .collect();
    assert!(
        open.is_empty(),
        "{} helpers have no dispatcher and no refusal: {open:#?}",
        open.len(),
    );
}

#[test]
fn answered_helpers_are_not_unbound() {
    for &name in ANSWERED {
        assert_eq!(unbound(name), None, "{name}: unexpected unbound owner");
    }
}

#[test]
fn every_inventory_name_has_one_disposition() {
    let inventory = gobby_workflows::condition::helpers::INVENTORY;
    assert_eq!(
        DEFERRED.len()
            + DORMANT.len()
            + UNWIRED.len()
            + PATH_DISPATCH_PENDING.len()
            + WORKSPACE_DISPATCH_PENDING.len()
            + SESSION_DISPATCH_PENDING.len()
            + TASK_DISPATCH_PENDING.len()
            + ANSWERED.len(),
        inventory.len(),
    );
    for &name in inventory {
        let listed = DEFERRED
            .iter()
            .map(|&(entry, _, _)| entry)
            .chain(DORMANT.iter().copied())
            .chain(UNWIRED.iter().copied())
            .chain(PATH_DISPATCH_PENDING.iter().copied())
            .chain(WORKSPACE_DISPATCH_PENDING.iter().copied())
            .chain(SESSION_DISPATCH_PENDING.iter().copied())
            .chain(TASK_DISPATCH_PENDING.iter().copied())
            .chain(ANSWERED.iter().copied())
            .filter(|&entry| entry == name)
            .count();
        assert_eq!(listed, 1, "{name}: listed {listed} times");
    }
}
