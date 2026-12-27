//! The Python signature of every helper a dry run answers without running it, and a port of
//! `inspect.Signature.bind` over a call's shape. Python's dry run binds each such call before it
//! reports that the helper needs runtime context (`_unavailable_helper` in
//! `src/gobby/workflows/rule_validation.py`), so a call that cannot bind is an error there.
//!
//! The rows cover the rule inventory less the builtins, which the evaluator checks itself, and
//! the closure-policy helpers. Every parameter is positional-or-keyword, `*args`, or keyword-only
//! with a default; no helper takes `**kwargs` or a positional-only parameter.

/// How a parameter binds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Positional or keyword.
    Plain,
    /// `*args`: every positional argument left over.
    Star,
    /// After `*` or `*args`: by keyword only.
    KeywordOnly,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Param {
    name: &'static str,
    kind: Kind,
    default: bool,
}

const fn required(name: &'static str) -> Param {
    Param {
        name,
        kind: Kind::Plain,
        default: false,
    }
}

const fn optional(name: &'static str) -> Param {
    Param {
        name,
        kind: Kind::Plain,
        default: true,
    }
}

const fn star(name: &'static str) -> Param {
    Param {
        name,
        kind: Kind::Star,
        default: false,
    }
}

/// A keyword-only parameter with a default.
const fn keyword(name: &'static str) -> Param {
    Param {
        name,
        kind: Kind::KeywordOnly,
        default: true,
    }
}

/// Every declared signature, sorted by helper name.
const SIGNATURES: &[(&str, &[Param])] = &[
    (
        "agent_workspace_read_violation",
        &[
            required("event_data"),
            required("tool_input"),
            required("variables"),
            required("caller_id"),
        ],
    ),
    ("agent_workspace_write_dirs", &[required("variables")]),
    (
        "agent_workspace_write_violation",
        &[
            required("event_data"),
            required("tool_input"),
            required("variables"),
            required("caller_id"),
        ],
    ),
    (
        "all_tasks_have_label",
        &[required("task_id_or_ids"), required("label")],
    ),
    ("approval_command_word_expansion", &[required("command")]),
    (
        "assistant_response_matches_any",
        &[required("patterns"), optional("regex")],
    ),
    (
        "blocks_direct_provider_launch",
        &[required("tool_name"), required("tool_input")],
    ),
    (
        "claimed_task_source_code_write",
        &[required("tool_input"), optional("event_data")],
    ),
    ("claims_without_edit_target", &[required("variables")]),
    (
        "command_sets_environment",
        &[required("command"), required("variable")],
    ),
    ("context_instructions", &[optional("core")]),
    (
        "credential_file_access",
        &[required("event_data"), required("tool_input")],
    ),
    ("first_unloaded_instruction", &[required("references")]),
    ("get_touched_file_paths", &[required("tool_input")]),
    ("git_mutating_mcp_call", &[required("event_data")]),
    ("has_active_agent_wait", &[]),
    ("has_active_coordination_wait", &[]),
    ("has_durable_stop_wait", &[]),
    (
        "has_open_tool_error",
        &[required("tool"), required("arguments")],
    ),
    ("has_pending_messages", &[required("session_id")]),
    ("has_stop_signal", &[required("session_id")]),
    (
        "holds_capability",
        &[required("capabilities"), required("capability")],
    ),
    ("is_argumentless_proxy_tool", &[required("tool_input")]),
    (
        "is_current_plan_artifact",
        &[required("file_path"), required("artifact_path")],
    ),
    ("is_discovery_tool", &[required("tool_name")]),
    ("is_message_delivery_tool", &[required("tool_name")]),
    ("is_operator_tool", &[required("tool_name")]),
    ("is_plan_file", &[required("file_path"), optional("source")]),
    ("is_tool_unlocked", &[required("ti")]),
    ("is_validation_command", &[required("command")]),
    ("latest_attestation", &[required("kind")]),
    ("mcp_called", &[required("server"), optional("tool")]),
    ("mcp_failed", &[required("server"), required("tool")]),
    (
        "mcp_result_has",
        &[
            required("server"),
            required("tool"),
            required("field"),
            required("value"),
        ],
    ),
    (
        "mcp_result_is_null",
        &[required("server"), required("tool")],
    ),
    ("missing_claimed_task_extra_skills", &[]),
    (
        "navigation_requires_index",
        &[required("data"), optional("action"), optional("broad_only")],
    ),
    ("network_override_allowed", &[required("caller_ref")]),
    ("normalize_path", &[required("p")]),
    ("operator_session", &[required("caller_id")]),
    ("outstanding_monolith_paths", &[]),
    ("paths_match", &[required("paths"), required("patterns")]),
    ("paths_written_this_turn", &[required("paths")]),
    ("pending_message_count", &[required("session_id")]),
    ("pending_selection_fence_calls", &[required("task_ref")]),
    (
        "plan_write_paths_allowed",
        &[
            required("tool_input"),
            required("provider"),
            optional("artifact_path"),
            optional("require_current_artifact"),
            optional("plan_files"),
        ],
    ),
    (
        "projected_definition_pins",
        &[optional("tool_input"), optional("event_data")],
    ),
    (
        "projected_monolith_paths",
        &[optional("tool_input"), optional("event_data")],
    ),
    ("remote_fetch_execution", &[required("command")]),
    (
        "requires_task_for_any_touched_file",
        &[
            required("tool_input"),
            optional("source"),
            optional("plan_mode"),
            optional("event_data"),
            optional("allow_plan_artifacts"),
            optional("exempt_path_patterns"),
        ],
    ),
    ("schema_lease_key", &[required("tool_input")]),
    (
        "seat_readiness_completed",
        &[required("caller_id"), required("output")],
    ),
    (
        "send_keys_target_in_scope",
        &[required("caller_ref"), required("target_ref")],
    ),
    (
        "send_message_target_allowed",
        &[
            required("caller_ref"),
            required("agent_type"),
            required("target"),
        ],
    ),
    (
        "session_composer_state",
        &[required("caller_ref"), required("target_ref")],
    ),
    (
        "session_declared_paths_cover",
        &[required("caller_id"), required("paths")],
    ),
    (
        "session_has_capability",
        &[required("caller_id"), required("capability")],
    ),
    (
        "session_refs_equal",
        &[
            required("caller_ref"),
            required("left_ref"),
            required("right_ref"),
        ],
    ),
    (
        "session_transcript_write",
        &[required("event_data"), required("tool_input")],
    ),
    ("shell_command_consumes_code_review", &[required("command")]),
    ("shell_command_invokes_gcode", &[required("command")]),
    ("shell_command_runs_ocr_review", &[required("command")]),
    ("skill_fetch_batch_directive", &[required("names")]),
    ("skill_fetch_directive", &[required("name")]),
    ("skill_loaded", &[required("name")]),
    (
        "spawn_capabilities_allowed",
        &[
            required("caller_id"),
            required("agent"),
            optional("project_path"),
            optional("parent_session_id"),
            optional("authority_capability"),
        ],
    ),
    (
        "spawn_target_allowed",
        &[
            required("caller_ref"),
            required("tool_name"),
            required("agent"),
        ],
    ),
    (
        "spawner_admitted",
        &[
            required("caller_id"),
            required("agent"),
            optional("project_path"),
            optional("parent_session_id"),
        ],
    ),
    (
        "task_commit_project_path_allowlist_violation",
        &[required("event_data"), required("tool_input")],
    ),
    ("task_has_no_commits", &[required("task_id")]),
    (
        "task_mutation_requires_tasks_skill",
        &[optional("tool_input"), optional("event_data")],
    ),
    ("task_needs_human_review", &[required("task_id")]),
    ("task_state_in", &[required("task_id"), star("states")]),
    ("task_type_in", &[required("task_id_or_ids"), star("types")]),
    (
        "temp_scratchpad_write",
        &[required("event_data"), required("tool_input")],
    ),
    ("temp_write_admitted_dirs", &[required("variables")]),
    ("time_in_windows", &[required("windows"), keyword("now")]),
    ("timestamp", &[required("value")]),
    ("tool_call_failed", &[]),
    ("tool_call_succeeded", &[]),
    (
        "touches_claude_memory_path",
        &[required("event_data"), required("tool_input")],
    ),
    (
        "touches_docker_policy_path",
        &[required("event_data"), required("tool_input")],
    ),
    (
        "touches_ui_design_path",
        &[required("event_data"), required("tool_input")],
    ),
    ("wrapped_validation_command", &[required("command")]),
    (
        "write_paths_match",
        &[
            required("event_data"),
            required("tool_input"),
            required("pattern"),
        ],
    ),
    (
        "write_paths_within",
        &[
            required("event_data"),
            required("tool_input"),
            required("dirs"),
        ],
    ),
];

/// The declared signature of the helper `name`, if it has one.
pub(crate) fn signature(name: &str) -> Option<&'static [Param]> {
    SIGNATURES
        .binary_search_by(|(declared, _)| declared.cmp(&name))
        .ok()
        .map(|index| SIGNATURES[index].1)
}

/// Binds a call of `positional` arguments and `keywords` (named in source order) to `params` as
/// `inspect.Signature.bind` does, returning its `TypeError` text when the call cannot bind. Only
/// the call's shape is read, never an argument value.
pub(crate) fn bind(params: &[Param], positional: usize, keywords: &[&str]) -> Result<(), String> {
    let named = |param: &Param| keywords.contains(&param.name);
    let mut params = params.iter();
    // The positional pass: each argument takes the next parameter, and `*args` takes the rest.
    let mut starred = false;
    for _ in 0..positional {
        match params.next() {
            None => return Err(too_many()),
            Some(param) if param.kind == Kind::KeywordOnly => return Err(too_many()),
            Some(param) if param.kind == Kind::Star => {
                starred = true;
                break;
            }
            Some(param) if named(param) => {
                return Err(format!("multiple values for argument '{}'", param.name));
            }
            Some(_) => {}
        }
    }
    // Positional arguments ran out first: Python looks at one more parameter here, which the
    // keyword pass then starts from unless it is `*args` or is missing.
    let mut resume = None;
    if !starred && let Some(param) = params.next() {
        match param.kind {
            Kind::Star => {}
            _ if named(param) || param.default => resume = Some(param),
            Kind::KeywordOnly => {
                return Err(format!(
                    "missing a required keyword-only argument: '{}'",
                    param.name
                ));
            }
            Kind::Plain => {
                return Err(format!("missing a required argument: '{}'", param.name));
            }
        }
    }
    // The keyword pass over the parameters left.
    let mut used = vec![false; keywords.len()];
    for param in resume.into_iter().chain(params) {
        if param.kind == Kind::Star {
            continue;
        }
        match keywords.iter().position(|keyword| *keyword == param.name) {
            Some(index) => used[index] = true,
            None if param.default => {}
            None => return Err(format!("missing a required argument: '{}'", param.name)),
        }
    }
    match keywords.iter().zip(&used).find(|(_, used)| !**used) {
        Some((keyword, _)) => Err(format!("got an unexpected keyword argument '{keyword}'")),
        None => Ok(()),
    }
}

fn too_many() -> String {
    "too many positional arguments".to_owned()
}

#[cfg(test)]
mod tests {
    use super::{SIGNATURES, bind, signature};
    use crate::condition::helpers::INVENTORY;
    use crate::engine::compiled::closure_functions;

    /// The builtins the evaluator calls itself; they carry no declared signature.
    const BUILTINS: [&str; 9] = [
        "all",
        "any",
        "bool",
        "dict",
        "int",
        "isinstance",
        "len",
        "list",
        "str",
    ];

    const CLOSURE_HELPERS: [&str; 4] = [
        "holds_capability",
        "latest_attestation",
        "paths_match",
        "timestamp",
    ];

    #[test]
    fn every_helper_that_needs_runtime_context_has_a_signature() {
        assert!(SIGNATURES.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for name in INVENTORY {
            assert_eq!(
                signature(name).is_some(),
                !BUILTINS.contains(name),
                "{name}"
            );
        }
        for name in CLOSURE_HELPERS {
            assert!(closure_functions(name), "{name}");
            assert!(signature(name).is_some(), "{name}");
        }
        assert_eq!(
            SIGNATURES.len(),
            INVENTORY.len() - BUILTINS.len() + CLOSURE_HELPERS.len()
        );
    }

    /// Python's `Signature.bind` text for the same calls (CPython 3.14.3).
    #[test]
    fn binding_matches_python() {
        let cases: &[(&str, usize, &[&str], Option<&str>)] = &[
            ("has_active_agent_wait", 0, &[], None),
            (
                "has_active_agent_wait",
                1,
                &[],
                Some("too many positional arguments"),
            ),
            (
                "has_active_agent_wait",
                0,
                &["x"],
                Some("got an unexpected keyword argument 'x'"),
            ),
            ("skill_loaded", 1, &[], None),
            ("skill_loaded", 0, &["name"], None),
            (
                "skill_loaded",
                0,
                &[],
                Some("missing a required argument: 'name'"),
            ),
            (
                "skill_loaded",
                2,
                &[],
                Some("too many positional arguments"),
            ),
            (
                "skill_loaded",
                0,
                &["other"],
                Some("missing a required argument: 'name'"),
            ),
            (
                "skill_loaded",
                1,
                &["name"],
                Some("multiple values for argument 'name'"),
            ),
            ("mcp_called", 1, &[], None),
            ("mcp_called", 2, &[], None),
            ("mcp_called", 3, &[], Some("too many positional arguments")),
            ("task_state_in", 4, &[], None),
            (
                "task_state_in",
                0,
                &[],
                Some("missing a required argument: 'task_id'"),
            ),
            (
                "task_state_in",
                1,
                &["states"],
                Some("got an unexpected keyword argument 'states'"),
            ),
            ("time_in_windows", 1, &["now"], None),
            (
                "time_in_windows",
                2,
                &[],
                Some("too many positional arguments"),
            ),
            (
                "latest_attestation",
                0,
                &[],
                Some("missing a required argument: 'kind'"),
            ),
            (
                "holds_capability",
                1,
                &[],
                Some("missing a required argument: 'capability'"),
            ),
            ("holds_capability", 2, &[], None),
        ];
        for (name, positional, keywords, expected) in cases {
            let params = signature(name).unwrap_or_else(|| panic!("{name} has no signature"));
            assert_eq!(
                bind(params, *positional, keywords).err().as_deref(),
                *expected,
                "{name}({positional}, {keywords:?})"
            );
        }
    }

    /// Any call shape binds or refuses; none panics, whatever its counts or keyword names.
    #[test]
    fn binding_is_total_over_call_shapes() {
        let names = ["name", "other", "now", "states", "task_id", "name"];
        for (helper, params) in SIGNATURES {
            for positional in 0..=params.len() + 2 {
                for mask in 0u32..(1 << names.len()) {
                    let keywords: Vec<&str> = names
                        .iter()
                        .enumerate()
                        .filter(|(bit, _)| mask & (1 << bit) != 0)
                        .map(|(_, name)| *name)
                        .collect();
                    let refused = bind(params, positional, &keywords).is_err();
                    if positional > params.len()
                        && !params.iter().any(|p| p.kind == super::Kind::Star)
                    {
                        assert!(refused, "{helper}({positional}, {keywords:?})");
                    }
                }
            }
        }
    }
}
