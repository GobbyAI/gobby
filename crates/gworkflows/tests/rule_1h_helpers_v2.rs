#[path = "rule_1h_support/helpers_v2.rs"]
mod helpers;

use std::collections::VecDeque;

use helpers::{DescriptionSite, Failure, HelperCase, Invocation, Outcome, run};
use serde_json::{Value, json};

const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const TARGET: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const FOREIGN_PROJECT: &str = "44444444-4444-4444-8444-444444444444";

type Step = (Invocation, Outcome);

fn check(
    case: HelperCase,
    input: Value,
    script: impl IntoIterator<Item = Step>,
    expected: Outcome,
) -> Result<(), String> {
    let mut pending: VecDeque<_> = script.into_iter().collect();
    let mut unexpected = Vec::new();
    let mut seam = |call| match pending.pop_front() {
        Some((expected, reply)) if call == expected => reply,
        next => {
            unexpected.push((call, next));
            Err(Failure::Unavailable)
        }
    };
    let mut evaluated = Vec::new();
    let mut evaluate = |source: &str| {
        evaluated.push(source.to_owned());
        Err(Failure::UnexpectedEvaluation)
    };
    let result = run(case, input.clone(), &mut seam, &mut evaluate);
    if result != expected {
        return Err(format!(
            "{case:?} {input}: expected {expected:?}, got {result:?}"
        ));
    }
    if !evaluated.is_empty() {
        return Err(format!("{case:?}: unexpected evaluation of {evaluated:?}"));
    }
    if !unexpected.is_empty() {
        return Err(format!("{case:?}: unexpected seam calls {unexpected:?}"));
    }
    if !pending.is_empty() {
        return Err(format!("{case:?}: unused seam replies {pending:?}"));
    }
    Ok(())
}

// Union of the published Python builders and their path/session registrations:
// safe_evaluator.py:428–447, 478–828, engine/templating.py:51–102,
// condition_helpers_paths.py:374–383 and condition_helpers_sessions.py:545–618.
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

#[test]
fn every_helper_name_resolves() -> Result<(), String> {
    // The test driver presents the resolved inventory in sorted name order.
    check(
        HelperCase::Inventory,
        json!(null),
        [],
        Ok(json!(PYTHON_HELPERS)),
    )?;
    Ok(())
}

#[test]
fn regex_validation_and_runtime_share_prepared_patterns() -> Result<(), String> {
    // regex_validation.py:58–103 extracts the field and literal. Runtime
    // write_paths_match fullmatches (condition_helpers_paths.py:74–99).
    let pattern = "/synthetic/docs/.*[.]md";
    let path = "/synthetic/docs/é.md";
    let source = "write_paths_match(event.data, tool_input, '/synthetic/docs/.*[.]md')";
    let spec =
        json!({"field": "when", "pattern": pattern, "mode": "fullmatch", "ignore_case": false});
    let input = json!({"source": source, "field": "when", "paths": [path]});
    let search = || Invocation::Search(json!({"prepared": "p0", "subject": path, "start": 0}));
    for (end, matched) in [(path.len(), true), (path.len() - 1, false)] {
        check(
            HelperCase::PrepareAndMatch,
            input.clone(),
            [
                (Invocation::Compile(spec.clone()), Ok(json!("p0"))),
                (search(), Ok(json!({"group0": [0, end]}))),
            ],
            Ok(json!({"specs": [spec], "matched": matched})),
        )?;
    }
    check(
        HelperCase::PrepareAndMatch,
        input.clone(),
        [(Invocation::Compile(spec.clone()), Err(Failure::Matcher))],
        Err(Failure::Matcher),
    )?;
    check(
        HelperCase::PrepareAndMatch,
        input,
        [
            (Invocation::Compile(spec), Ok(json!("p0"))),
            (search(), Err(Failure::Matcher)),
        ],
        Err(Failure::Matcher),
    )?;
    check(
        HelperCase::AdmitRegexes,
        json!({"when": "assistant_response_matches_any(['[literal'], regex=False)"}),
        [],
        Ok(json!([])),
    )?;
    check(
        HelperCase::AssistantResponse,
        json!({"text": "A [LITERAL entry", "patterns": ["[literal"], "regex": false}),
        [],
        Ok(json!("[LITERAL")),
    )?;
    let spec = json!({"field": "when", "pattern": "word", "mode": "search", "ignore_case": true});
    check(
        HelperCase::AdmitRegexes,
        json!({"when": "assistant_response_matches_any(patterns=['word'], regex=true)"}),
        [(Invocation::Compile(spec.clone()), Ok(json!("p1")))],
        Ok(json!([spec])),
    )?;
    Ok(())
}

#[test]
fn site_row_9_write_scope_fails_closed() -> Result<(), String> {
    // write_paths_within accepts only proven component-wise containment.
    for (path, expected) in [
        ("/synthetic/docs/item.md", true),
        ("/synthetic/docs-other/item.md", false),
    ] {
        let query = json!({"checkout": "/synthetic", "tool_input": {"file_path": path}});
        check(
            HelperCase::WriteScope,
            json!({"query": query, "dirs": ["docs"]}),
            [(Invocation::CheckoutPaths(query.clone()), Ok(json!([path])))],
            Ok(json!(expected)),
        )?;
    }
    let query = json!({"checkout": "/synthetic", "tool_input": {"file_path": "docs/item.md"}});
    check(
        HelperCase::WriteScope,
        json!({"query": query, "dirs": ["docs"]}),
        [(
            Invocation::CheckoutPaths(query.clone()),
            Err(Failure::UnavailableReader),
        )],
        Ok(json!(false)),
    )?;
    Ok(())
}

#[test]
fn protected_operand_and_unknown_reads_refuse() -> Result<(), String> {
    // credential_file_policy.py:177–245 refuses the protected or indeterminate
    // operand. These inputs are never opened or executed.
    for (path, resolution, protected) in [
        (
            "~/.gobby/bootstrap.yaml",
            Ok(json!("/synthetic/home/.gobby/bootstrap.yaml")),
            true,
        ),
        (
            "~/.gobby/synthetic-neighbor.txt",
            Ok(json!("/synthetic/home/.gobby/synthetic-neighbor.txt")),
            false,
        ),
        ("relative.txt", Err(Failure::UnavailableReader), true),
    ] {
        check(
            HelperCase::CredentialPaths,
            json!({"kind": "read", "path": path, "home": "/synthetic/home", "checkout": "/synthetic/project"}),
            [(
                Invocation::CheckoutPaths(json!({"path": path, "checkout": "/synthetic/project"})),
                resolution,
            )],
            Ok(json!({"protected": protected})),
        )?;
    }
    Ok(())
}

#[test]
fn session_scope_and_capabilities_match_python() -> Result<(), String> {
    // condition_helpers_sessions.py:90–128 delegates project/agent-tree scope.
    for (project, related, expected) in [
        (PROJECT, false, true),
        (FOREIGN_PROJECT, false, false),
        (FOREIGN_PROJECT, true, true),
    ] {
        check(
            HelperCase::SessionScope,
            json!({"caller": SESSION, "target": TARGET}),
            [
                (
                    Invocation::Session(json!(SESSION)),
                    Ok(json!({"project_id": PROJECT})),
                ),
                (
                    Invocation::Session(json!(TARGET)),
                    Ok(json!({"project_id": project, "parent_id": related.then_some(SESSION)})),
                ),
            ],
            Ok(json!(expected)),
        )?;
    }
    check_capabilities(json!(["*"]), true, false)?;
    Ok(())
}

#[test]
fn holds_capability_and_declares_keep_distinct_wildcard_semantics() -> Result<(), String> {
    // agent_models.py:31–45,431–437 distinguishes wildcard and literal grants.
    check_capabilities(json!(["*"]), true, false)?;
    check_capabilities(json!(["synthetic_feature"]), true, true)?;
    check_capabilities(json!(["unrelated"]), false, false)?;
    Ok(())
}

fn check_capabilities(capabilities: Value, holds: bool, declares: bool) -> Result<(), String> {
    check(
        HelperCase::Capabilities,
        json!({"session": SESSION, "capability": "synthetic_feature"}),
        [(
            Invocation::Definition(json!(SESSION)),
            Ok(json!({"enabled": true, "capabilities": capabilities})),
        )],
        Ok(json!({"holds": holds, "declares": declares})),
    )?;
    Ok(())
}

#[test]
fn session_declared_paths_cover_matches_declared_scope() -> Result<(), String> {
    // agent_resolver.py:61–65 and agent_models.py:439–449 require a resolved
    // grant, nonempty paths and a complete component-wise match.
    let definition = json!({"enabled": true, "capabilities": ["direct_integration_commit"], "direct_integration_commit_paths": ["docs/*.md"]});
    for (paths, resolved, expected) in [
        (json!(["docs/a.md", "docs/b.md"]), definition.clone(), true),
        (
            json!(["docs/a.md", "docs/deeper/b.md"]),
            definition.clone(),
            false,
        ),
        (json!([]), definition, false),
        (json!(["docs/a.md"]), Value::Null, false),
    ] {
        check(
            HelperCase::DeclaredPaths,
            json!({"session": SESSION, "paths": paths}),
            [(Invocation::Definition(json!(SESSION)), Ok(resolved))],
            Ok(json!(expected)),
        )?;
    }
    Ok(())
}

#[test]
fn assistant_response_scans_the_complete_value() -> Result<(), String> {
    // The corpus boundary case uses offsets 7,999, 8,000 and 8,001.
    // D33: the whole response is scanned, so a match past Python's 8,000-character cut is found.
    let text = format!("{}abc", "é".repeat(7_998));
    for (pattern, expected) in [("a", json!("a")), ("b", json!("b")), ("c", json!("c"))] {
        check(
            HelperCase::AssistantResponse,
            json!({"text": text, "patterns": [pattern], "regex": false}),
            [],
            Ok(expected),
        )?;
    }
    // The quotation closes at offset 8,000: Python's cut dropped its closing quote and found
    // `word`; the complete quotation is cited, so it is masked and nothing matches.
    for (text, expected) in [
        ("\u{60}word\u{60} WORD".to_owned(), json!("WORD")),
        (format!("{}\"word\"", "é".repeat(7_995)), Value::Null),
    ] {
        check(
            HelperCase::AssistantResponse,
            json!({"text": text, "patterns": ["word"], "regex": false}),
            [],
            Ok(expected),
        )?;
    }
    Ok(())
}

#[test]
fn helper_read_limits_match_python() -> Result<(), String> {
    // definition_pins.py:362–379: the post-stat read is bounded too.
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    let path = "/synthetic/project/condition.py";
    for (stat_bytes, read_bytes, expected) in [
        (MAX_BYTES, Some(MAX_BYTES), Ok(json!(MAX_BYTES))),
        (MAX_BYTES + 1, None, Err(Failure::Resource)),
        (MAX_BYTES, Some(MAX_BYTES + 1), Err(Failure::Resource)),
    ] {
        let script = read_bytes.map(|size| {
            (
                Invocation::Read(json!({"path": path, "limit": MAX_BYTES + 1})),
                Ok(json!("x".repeat(size))),
            )
        });
        check(
            HelperCase::ReadDefinition,
            json!({"path": path, "stat_bytes": stat_bytes}),
            script,
            expected,
        )?;
    }

    // condition_helpers_sessions.py:187–214 permits five launcher hops.
    for (hops, expected) in [(5, Ok(json!("session-5"))), (6, Err(Failure::LaunchDepth))] {
        let script = (0..=5).map(|index| {
            let id = format!("session-{index}");
            let parent = (index < hops).then(|| format!("session-{}", index + 1));
            let source = if parent.is_some() {
                "pipeline"
            } else {
                "synthetic"
            };
            (
                Invocation::Session(json!(id)),
                Ok(json!({"id": id, "source": source, "parent_id": parent})),
            )
        });
        check(
            HelperCase::LaunchAuthority,
            json!({"caller": "session-0"}),
            script,
            expected,
        )?;
    }
    Ok(())
}

// Keep the shell-helper pending cases executable and the pending inventory
// explicit until their owning green binds them.
type PendingCase = fn() -> Result<(), String>;

const SHELL_HELPERS_PENDING: &[(&str, PendingCase)] = &[];

#[test]
fn shell_helpers_pending_inventory_is_exact() {
    let names: Vec<_> = SHELL_HELPERS_PENDING
        .iter()
        .map(|(name, _)| *name)
        .collect();
    assert!(
        names.is_empty(),
        "unexpected pending shell helpers: {names:?}"
    );
}

#[test]
fn shell_helpers_pending_rows_remain_unbound() -> Result<(), String> {
    // The pending inventory and the binding must agree as helpers graduate.
    let expected = if SHELL_HELPERS_PENDING
        .iter()
        .any(|(name, _)| *name == "remote_fetch_read_limits")
    {
        Err(Failure::Unavailable)
    } else {
        Ok(json!(false))
    };
    check(
        HelperCase::RemoteFetch,
        json!({"command": "echo synthetic", "depth": 0}),
        [],
        expected,
    )?;
    Ok(())
}

#[test]
fn remote_fetch_read_limits() -> Result<(), String> {
    // remote_fetch_guard.py:310–312 and remote_fetch_shell.py:88 apply the
    // max wrapper depth and command length before the conservative fetch check.
    let fetch = "curl https://example.invalid/data";
    let nested = |depth| (0..depth).fold(fetch.to_owned(), |body, _| format!("echo $({body})"));
    let padded = |length| format!("{fetch}{}", " ".repeat(length - fetch.len()));
    // Python dirname permits a repeated internal slash, while these other
    // spellings have a different parent and cannot establish a data consumer.
    let standard_paths = [
        ("/bin//cat", false),
        ("/bin/cat/", true),
        ("//bin/cat", true),
    ]
    .map(|(path, expected)| (format!("{fetch} | {path}"), expected));
    for (command, expected) in [
        (nested(8), false),
        (nested(9), true),
        (padded(65_536), false),
        (padded(65_537), true),
    ]
    .into_iter()
    .chain(standard_paths)
    {
        check(
            HelperCase::RemoteFetch,
            json!({"command": command}),
            [],
            Ok(json!(expected)),
        )?;
    }
    Ok(())
}

#[test]
fn remote_fetch_work_limits() {
    const INPUT_LIMIT: usize = 64 * 1024;
    let benign = |len: usize| {
        let mut command = String::from("echo synthetic");
        command.push_str(&" ".repeat(len - command.len()));
        command
    };

    // The collision adds one underscore to each marker prefix. The resulting
    // 834 marker words and 88 padding bytes reach the 128 KiB rendered limit.
    let rendered_boundary = |padding| {
        format!(
            "echo __gobby_fetch_capture_{} {}{}",
            "_".repeat(128),
            "$(:) ".repeat(834),
            " ".repeat(padding),
        )
    };

    let mut failures = Vec::new();
    for (label, command, expected) in [
        ("input at limit", benign(INPUT_LIMIT), false),
        ("input above limit", benign(INPUT_LIMIT + 1), true),
        ("render at limit", rendered_boundary(88), false),
        ("render above limit", rendered_boundary(89), true),
    ] {
        let result = run(
            HelperCase::RemoteFetch,
            json!({"command": command}),
            &mut |call| panic!("unexpected remote fetch seam call: {call:?}"),
            &mut |_| panic!("unexpected remote fetch evaluator callback"),
        );
        if result != Ok(json!(expected)) {
            failures.push((label, expected, result));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn delivery_tool_classification_is_pure() -> Result<(), String> {
    // enforcement/blocking.py:106–110,203–215 classifies a fixed tool set.
    for (name, expected) in [
        (Some("get_inter_session_message"), true),
        (Some("get_inter_session_messages"), true),
        (Some("get_attachment"), true),
        (Some("send_message"), false),
        (Some(""), false),
        (None, false),
    ] {
        check(
            HelperCase::DeliveryTool,
            json!(name),
            [],
            Ok(json!(expected)),
        )?;
    }
    Ok(())
}

#[test]
fn pending_messages_require_bound_session_reads() -> Result<(), String> {
    // engine/templating.py:322–342 supplies the operations and UUID. The
    // scripted reader decides whether the valid session's queue is empty.
    for (has, count) in [(true, 2), (false, 0)] {
        check(
            HelperCase::PendingMessages,
            json!({"session": SESSION, "query": "both"}),
            [
                (
                    Invocation::HasPendingMessages(json!(SESSION)),
                    Ok(json!(has)),
                ),
                (
                    Invocation::PendingMessageCount(json!(SESSION)),
                    Ok(json!(count)),
                ),
            ],
            Ok(json!([has, count])),
        )?;
    }
    for (query, call) in [
        ("has", Invocation::HasPendingMessages(json!(SESSION))),
        ("count", Invocation::PendingMessageCount(json!(SESSION))),
    ] {
        check(
            HelperCase::PendingMessages,
            json!({"session": SESSION, "query": query}),
            [(call, Err(Failure::UnavailableReader))],
            Err(Failure::UnavailableReader),
        )?;
    }
    Ok(())
}

#[test]
fn pending_messages_rejects_non_uuid_without_a_query() -> Result<(), String> {
    check(
        HelperCase::PendingMessages,
        json!({"session": "synthetic-not-a-uuid", "query": "both"}),
        [],
        Ok(json!([false, 0])),
    )?;
    Ok(())
}

#[test]
fn interpreter_paths_retains_syntax_fallback_and_protects_resource_failures() -> Result<(), String>
{
    // The credential corpus uses non-Python syntax, a safe neighbor and a NUL.
    for (path, expected) in [
        ("~/.gobby/bootstrap.yaml", true),
        ("~/.gobby/synthetic-neighbor.txt", false),
    ] {
        let source = format!("console.log(\"{path}\"); @");
        check(
            HelperCase::CredentialPaths,
            json!({"command": format!("node -e '{source}'"), "home": "/synthetic/home"}),
            [],
            Ok(json!({"protected": expected})),
        )?;
    }
    check(
        HelperCase::CredentialPaths,
        json!({"command": "node -e 'console.log(\"~/.gobby/bootstrap.yaml\"); \0'", "home": "/synthetic/home"}),
        [],
        Ok(json!({"protected": true, "cause": "nul"})),
    )?;
    for cause in ["resource", "opaque"] {
        check(
            HelperCase::CredentialPaths,
            json!({"command": "node -e '42'", "parse_fixture": cause}),
            [],
            Ok(json!({"protected": true, "cause": cause})),
        )?;
    }
    let source = format!("{}42{}", "(".repeat(201), ")".repeat(201));
    check(
        HelperCase::CredentialPaths,
        json!({"command": format!("node -e '{source}'")}),
        [],
        Ok(json!({"protected": true, "cause": "depth"})),
    )?;
    Ok(())
}

#[test]
fn credential_parser_dispositions_protect_with_fixed_causes() -> Result<(), String> {
    // Coordinator b8db7954: inject the typed production disposition rather than
    // generating malformed source. The benign interpreter operand is data only.
    for cause in ["unsupported", "decode", "value"] {
        check(
            HelperCase::CredentialPaths,
            json!({"command": "node -e '42'", "home": "/synthetic/home", "parse_fixture": cause}),
            [],
            Ok(json!({"protected": true, "cause": cause})),
        )?;
    }
    Ok(())
}

#[test]
fn credential_fold_limit_disposition_protects_with_fixed_cause() -> Result<(), String> {
    // Coordinator b8db7954: typed fold-budget failure, no amplified expression.
    check(
        HelperCase::CredentialPaths,
        json!({"command": "node -e '42'", "home": "/synthetic/home", "fold_fixture": "limit"}),
        [],
        Ok(json!({"protected": true, "cause": "fold"})),
    )?;
    Ok(())
}

#[test]
fn credential_literal_limit_counts_characters() -> Result<(), String> {
    // Coordinator a158308c: ordinary bounded literal data, including Unicode.
    // The interpreter command is classified only; it is never executed.
    for character in ['x', 'é'] {
        for (length, expected) in [
            (65_536, json!({"protected": false})),
            (65_537, json!({"protected": true, "cause": "fold"})),
        ] {
            let body = format!("\"{}\"", character.to_string().repeat(length));
            check(
                HelperCase::CredentialPaths,
                json!({"command": format!("python -c '{body}'"), "home": "/synthetic/home"}),
                [],
                Ok(expected),
            )?;
        }
    }
    Ok(())
}

#[test]
fn credential_literal_nested_fold_depth_counts_characters() -> Result<(), String> {
    // Real-input pair mirroring the Python car pin in
    // tests/hooks/test_credential_literal_fold_cap.py: each level of the synthetic two-slot format doubles the folded value, so depth N folds
    // 2^N characters. Depth 16 folds 65,536 (at the cap); depth 17 folds 131,072.
    // The interpreter command is classified only; it is never executed.
    for (depth, expected) in [
        (16, json!({"protected": false})),
        (17, json!({"protected": true, "cause": "fold"})),
    ] {
        let mut body = String::from("\"x\"");
        for _ in 0..depth {
            body = format!("\"{{0}}{{0}}\".format({body})");
        }
        check(
            HelperCase::CredentialPaths,
            json!({"command": format!("python -c '{body}'"), "home": "/synthetic/home"}),
            [],
            Ok(expected),
        )?;
    }
    Ok(())
}

#[test]
fn credential_literal_body_limit_accumulates_plain_values() -> Result<(), String> {
    // Ordinary, bounded literal values: no nested expansion or execution.
    let item = format!("\"{}\"", "x".repeat(60_000));
    let body = format!("({})", [item.as_str(); 5].join(", "));
    check(
        HelperCase::CredentialPaths,
        json!({"command": format!("python -c '{body}'"), "home": "/synthetic/home"}),
        [],
        Ok(json!({"protected": true, "cause": "fold"})),
    )?;
    Ok(())
}

#[test]
fn credential_literal_resolution_budget_is_shared_across_bodies() -> Result<(), String> {
    // Coordinator 83c18efc/4078d530: bounded, ordinary synthetic path data.
    // The classifier never executes these commands or opens a real file.
    let body = |start: usize, count: usize| {
        (start..start + count)
            .map(|index| format!("\"/synthetic/p{index}\""))
            .collect::<Vec<_>>()
            .join("; ")
    };
    for (command, expected) in [
        (
            format!("python -c '{}'", body(0, 64)),
            json!({"protected": false}),
        ),
        (
            format!("python -c '{}'", body(0, 65)),
            json!({"protected": true, "cause": "resource"}),
        ),
        (
            format!("python -c '{}'; python -c '{}'", body(0, 32), body(32, 32)),
            json!({"protected": false}),
        ),
        (
            format!("python -c '{}'; python -c '{}'", body(0, 33), body(33, 33)),
            json!({"protected": true, "cause": "resource"}),
        ),
    ] {
        check(
            HelperCase::CredentialPaths,
            json!({"command": command, "home": "/synthetic/home"}),
            [],
            Ok(expected),
        )?;
    }
    Ok(())
}

#[test]
fn credential_empty_root_set_protects_with_fixed_cause() -> Result<(), String> {
    // Coordinator b8db7954: absence of a trusted root must fail closed.
    check(
        HelperCase::CredentialPaths,
        json!({"command": "node -e '42'", "home": "/synthetic/home", "roots": []}),
        [],
        Ok(json!({"protected": true, "cause": "roots"})),
    )?;
    Ok(())
}

#[test]
fn definition_pin_parser_keeps_syntax_fallback_and_refuses_resource_failure() -> Result<(), String>
{
    // condition_helpers_definition_pins.py:194–211 checks YAML and regex after
    // SyntaxError. Use a single-word synthetic name to avoid the prose detector.
    for (source, pins) in [
        ("- agent: quartz", json!(["definition:quartz"])),
        ("agent = 'quartz' @", json!(["definition:quartz"])),
        ("- description: quartz", json!([])),
    ] {
        check(
            HelperCase::DefinitionPins,
            json!({"source": source, "names": ["quartz"]}),
            [],
            Ok(pins),
        )?;
    }
    for (fixture, failure) in [
        ("depth", Failure::Depth),
        ("resource", Failure::Resource),
        ("opaque", Failure::Opaque),
    ] {
        let source = "agent: 'quartz'";
        check(
            HelperCase::DefinitionPins,
            json!({"source": source, "names": ["quartz"], "parse_fixture": fixture}),
            [],
            Err(failure),
        )?;
    }
    Ok(())
}

#[test]
fn definition_pin_yaml_scalar_schema_disagreement_fails_closed() -> Result<(), String> {
    // condition_helpers_definition_pins.py:93-114,340-344. YAML 1.1's
    // booleans are not names; YAML 1.2 compatibility uncertainty refuses.
    // The document marker forces YAML fallback rather than Python annotations.
    for source in [
        "---\nagent: yes\n",
        "---\nagent: on\n",
        "---\nagent: off\n",
        "---\nrules:\n  on: quartz\n",
    ] {
        check(
            HelperCase::DefinitionPins,
            json!({"source": source, "names": ["yes", "on", "off"]}),
            [],
            Err(Failure::Resource),
        )?;
    }
    Ok(())
}

#[test]
fn definition_pin_yaml_merge_and_duplicate_disagreement_fail_closed() -> Result<(), String> {
    // condition_helpers_definition_pins.py:93-114,340-344. Python's safe
    // mapping sees the merged type and the last duplicate workflow value;
    // both oracle rows pin definition:quartz. A loader disagreement refuses.
    for source in [
        "---\nbase: &base\n  type: agent\nitem:\n  <<: *base\n  name: quartz\n",
        "---\nworkflow: synthetic-other\nworkflow: quartz\n",
    ] {
        check(
            HelperCase::DefinitionPins,
            json!({"source": source, "names": ["quartz"]}),
            [],
            Err(Failure::Resource),
        )?;
    }
    Ok(())
}

#[test]
fn definition_pin_yaml_scalar_alias_preserves_the_pin() -> Result<(), String> {
    // condition_helpers_definition_pins.py:93-114,340-344. An ordinary scalar
    // alias has the same selection value in both loaders.
    check(
        HelperCase::DefinitionPins,
        json!({"source": "---\nlabel: &ref quartz\nworkflow: *ref\n", "names": ["quartz"]}),
        [],
        Ok(json!(["definition:quartz"])),
    )?;
    Ok(())
}

#[test]
fn definition_pin_yaml_limits_refuse_without_a_generated_trigger() -> Result<(), String> {
    // Coordinator c269f537: inject typed fallback-loader failures at a plain
    // YAML document. No deep or multiplying YAML source is materialized.
    for (fixture, expected) in [("depth", Failure::Depth), ("resource", Failure::Resource)] {
        check(
            HelperCase::DefinitionPins,
            json!({"source": "---\nagent: quartz\n", "names": ["quartz"], "yaml_fixture": fixture}),
            [],
            Err(expected),
        )?;
    }
    Ok(())
}

#[test]
fn command_text_uses_posix_lexing_on_every_platform() -> Result<(), String> {
    // credential_file_policy.py:152–174 uses POSIX shlex regardless of host OS.
    for platform in ["macos", "linux", "windows"] {
        check(
            HelperCase::PosixCommand,
            json!({"platform": platform, "command": "node -e 'console.log(\"./synthetic notes.txt\"); @'"}),
            [],
            Ok(json!(["./synthetic notes.txt"])),
        )?;
        check(
            HelperCase::PosixCommand,
            json!({"platform": platform, "command": "node -e 'console.log(\"C:\\synthetic\\notes.txt\"); @'"}),
            [],
            Ok(json!(["C:\\synthetic\\notes.txt"])),
        )?;
        check(
            HelperCase::PosixCommand,
            json!({"platform": platform, "command": "node -e 'console.log(\"C:\\synthetic\\notes.txt\"); @"}),
            [],
            Ok(json!([])),
        )?;
    }
    Ok(())
}

#[test]
fn regex_extraction_parse_failure_refuses_admission() -> Result<(), String> {
    // regex_validation.py:58–70 formerly skipped SyntaxError and TokenError.
    for (source, expected) in [
        ("write_paths_match(,)", Failure::Syntax),
        ("write_paths_match(", Failure::Tokenization),
    ] {
        check(
            HelperCase::AdmitRegexes,
            json!({"when": source}),
            [],
            Err(expected),
        )?;
    }
    let source = "write_paths_match(event.data, tool_input, '/synthetic/.*')";
    for (fixture, failure) in [("depth", Failure::Depth), ("resource", Failure::Resource)] {
        check(
            HelperCase::AdmitRegexes,
            json!({"when": source, "parse_fixture": fixture}),
            [],
            Err(failure),
        )?;
    }
    check(
        HelperCase::AdmitRegexes,
        json!({"when": "assistant_response_matches_any(['[literal'])"}),
        [],
        Ok(json!([])),
    )?;
    Ok(())
}

#[test]
fn regex_traversal_refuses_executable_or_unproved_parse_errors() -> Result<(), String> {
    let source = "assistant_response_matches_any([";
    for definition in [
        json!({"enabled": false, "when": source}),
        json!({"effects": [{"type": "block", "when": source}]}),
        json!({"effects": [{"type": "block", "recovery_when": source}]}),
        json!({"attestation_shape": {"applies_when": source}}),
        json!({"effects": [{"type": "set_variable", "variable": "synthetic", "value": source}]}),
        json!({"unclassified": [{"text": source}]}),
    ] {
        check(
            HelperCase::AdmitRegexes,
            definition,
            [],
            Err(Failure::Tokenization),
        )?;
    }
    Ok(())
}

#[test]
fn regex_extraction_never_admits_verbose_flag() -> Result<(), String> {
    // Operator item 14 covers user-written verbose regex in every carrier.
    for definition in [
        json!({"when": "write_paths_match(event.data, tool_input, '(?x)/synthetic/.*')"}),
        json!({"when": "assistant_response_matches_any(['(?x)word'], regex=True)"}),
        json!({"regex": "(?x:word)"}),
        json!({"effects": [{"type": "set_variable", "variable": "synthetic", "value": "{{ text | regex_search('(?x)word') }}"}]}),
    ] {
        check(
            HelperCase::AdmitRegexes,
            definition,
            [],
            Err(Failure::VerboseFlag),
        )?;
    }
    Ok(())
}

#[test]
fn regex_traversal_distinguishes_pattern_keys_and_jinja_filters() -> Result<(), String> {
    // regex_validation.py:20–55 treats patterns as terminal and preserves
    // nested field indices. Jinja filter input never enters the Python parser.
    let definition = json!({
        "effects": [{
            "type": "set_variable",
            "variable": "synthetic",
            "value": "{{ text | regex_replace(pattern='[a-z]+', replacement='z') }}",
            // Valid regex with a literal opening parenthesis and a helper-name
            // trigger. Sending this raw carrier through Python would refuse it.
            "line_regex": ["write_paths_match[(]"],
        }]
    });
    let raw = json!({"field": "effects[0].line_regex[0]", "pattern": "write_paths_match[(]", "mode": "search", "ignore_case": false});
    let template = json!({"field": "effects[0].value", "pattern": "[a-z]+", "mode": "search", "ignore_case": false});
    check(
        HelperCase::AdmitRegexes,
        definition,
        [
            (Invocation::Compile(template.clone()), Ok(json!("jinja"))),
            (Invocation::Compile(raw.clone()), Ok(json!("raw"))),
        ],
        Ok(json!([template, raw])),
    )?;
    Ok(())
}

fn description_is_inert(site: DescriptionSite, input: Value) -> Result<(), String> {
    check(HelperCase::SyncDescription(site), input, [], Ok(json!([])))?;
    Ok(())
}

#[test]
fn regex_traversal_keeps_inert_prose_skip() -> Result<(), String> {
    description_is_inert(
        DescriptionSite::Normalized,
        json!({
            "body": {"when": "True"},
            "metadata": {"description": "Example write_paths_match( and {{ text | regex_search("}
        }),
    )?;
    Ok(())
}

#[test]
fn sync_rule_input_description_is_never_evaluated() -> Result<(), String> {
    // sync_rules.py:364 copies description from the flat YAML input.
    description_is_inert(
        DescriptionSite::Input,
        json!({"rule_data": {
            "when": "True",
            "description": "write_paths_match(event.data, tool_input, '/synthetic/input/.+')"
        }}),
    )?;
    Ok(())
}

#[test]
fn sync_rule_normalized_description_is_never_evaluated() -> Result<(), String> {
    // sync_rules.py:397 reads description from extracted metadata.
    description_is_inert(
        DescriptionSite::Normalized,
        json!({
            "body": {"when": "False"},
            "metadata": {"description": "Normalized example {{ term | regex_search('token') }}"}
        }),
    )?;
    Ok(())
}

#[test]
fn sync_rule_restore_description_is_never_evaluated() -> Result<(), String> {
    // sync_rules.py:417 passes description through the soft-delete restore.
    description_is_inert(
        DescriptionSite::Restore,
        json!({
            "existing": {
                "deleted_at": "2026-01-01T00:00:00Z",
                "definition_json": {"when": "False"},
                "description": "Old description"
            },
            "update_fields": {
                "definition_json": {"when": "True"},
                "description": "assistant_response_matches_any(['restore'], regex=True)"
            }
        }),
    )?;
    Ok(())
}

#[test]
fn sync_rule_update_description_is_never_evaluated() -> Result<(), String> {
    // sync_rules.py:440 refreshes an existing row. Only description changes.
    description_is_inert(
        DescriptionSite::Update,
        json!({
            "existing": {
                "deleted_at": null,
                "definition_json": {"when": "True"},
                "description": "Current description"
            },
            "update_fields": {"description": "Documentation: write_paths_match("}
        }),
    )?;
    Ok(())
}

#[test]
fn sync_rule_create_description_is_never_evaluated() -> Result<(), String> {
    // sync_rules.py:460 supplies a separate description on a new row.
    description_is_inert(
        DescriptionSite::Create,
        json!({
            "existing": null,
            "create_fields": {
                "name": "synthetic-rule-1h-description",
                "definition_json": {"when": "True"},
                "description": "Create example {{ text | regex_replace('old', 'new') }}"
            }
        }),
    )?;
    Ok(())
}
