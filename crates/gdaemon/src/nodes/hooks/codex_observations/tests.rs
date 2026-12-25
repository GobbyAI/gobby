use super::*;
use chrono::DateTime;
use std::io::Write;
use std::path::Path;

const MACHINE: Uuid = Uuid::from_u128(1);

#[path = "tests/retry_tests.rs"]
mod retry_tests;
#[path = "tests/shell_proof_tests.rs"]
mod shell_proof_tests;

fn private_directory() -> std::io::Result<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(directory)
}

fn session(transcript_path: &Path) -> SessionRow {
    SessionRow {
        id: Uuid::from_u128(2),
        external_id: "fixture-session".into(),
        machine_id: MACHINE,
        source: "codex".into(),
        project_id: Uuid::from_u128(3),
        status: None,
        transcript_path: Some(transcript_path.to_string_lossy().into_owned()),
        summary_path: None,
        summary_markdown: None,
        handoff_markdown: None,
        summary_source_context_hash: None,
        summary_generation_mode: None,
        summary_generated_at: None,
        git_branch: None,
        parent_session_id: None,
        transcript_processed: None,
        transcript_processing_failure_count: 0,
        transcript_processing_last_error_code: None,
        transcript_processing_last_error: None,
        transcript_processing_last_failed_at: None,
        reasoning_effort: None,
        agent_depth: None,
        spawned_by_agent_id: None,
        workflow_name: None,
        agent_run_id: None,
        context_injected: None,
        original_prompt: None,
        usage_input_tokens: None,
        usage_output_tokens: None,
        usage_cache_creation_tokens: None,
        usage_cache_read_tokens: None,
        context_window: None,
        context_used_tokens: None,
        context_usage_ratio: None,
        context_usage_source: None,
        context_usage_confidence: None,
        context_usage_updated_at: None,
        last_prompt_input_tokens: None,
        last_prompt_uncached_input_tokens: None,
        last_prompt_cache_read_tokens: None,
        last_prompt_cache_creation_tokens: None,
        last_completion_output_tokens: None,
        terminal_context: None,
        seq_num: None,
        model: None,
        is_local: true,
        had_edits: None,
        chat_mode: None,
        message_count: None,
        turn_count: None,
        tool_call_count: None,
        last_assistant_content: None,
        approved_tools_json: None,
        session_type: "terminal".into(),
        sandbox_enabled: None,
        sandbox_policy_hash: None,
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        last_activity: DateTime::UNIX_EPOCH,
        workspace_path: None,
        workspace_generation: 0,
        startup_claim_generation: 0,
        startup_claim_owner: None,
        startup_claim_state: String::new(),
        status_line: None,
        project_name: None,
    }
}

#[test]
fn reads_reasoning_effort_from_admitted_rollout() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
    )?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    assert_eq!(
        observations
            .observed_reasoning_effort(&Map::new())
            .as_deref(),
        Some("high")
    );
    Ok(())
}

#[test]
fn reads_matching_completed_command_from_admitted_rollout() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    let completed = serde_json::json!({
        "type": "event_msg",
        "payload": {
            "type": "item_completed",
            "item": {
                "id": "command-1",
                "type": "CommandExecution",
                "command": ["printf", "hello"],
                "cwd": "file:///tmp/fixture",
                "exit_code": 0,
                "aggregated_output": "hello"
            }
        }
    });
    std::fs::write(&path, format!("{completed}\n"))?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
    assert_eq!(
        observations.command_execution_result(&data),
        Some(CommandExecutionResult {
            command: "printf hello".into(),
            cwd: Some("/tmp/fixture".into()),
            exit_code: 0,
            success: true,
            output: "hello".into(),
        })
    );
    Ok(())
}

#[test]
fn reads_workdir_for_matching_pending_call() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    let workdir = directory.path().canonicalize()?;
    let call = serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "exec_command",
            "call_id": "pending-1",
            "arguments": serde_json::json!({"cmd": "printf hello", "workdir": workdir}).to_string()
        }
    });
    std::fs::write(&path, format!("{call}\n"))?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    assert_eq!(
        observations.pending_shell_call(&Map::new(), "printf hello"),
        Some(PendingShell::Proven {
            workdir: workdir.to_string_lossy().into_owned(),
            outer_call_id: None,
        })
    );
    Ok(())
}

#[test]
fn unreadable_pending_cell_names_why_it_blocks_the_proof() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    let call = serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "custom_tool_call",
            "name": "exec",
            "call_id": "computed-1",
            "input": "const c = \"pwd\"; text(await tools.exec_command({cmd:c,workdir:\"/repo\"}));"
        }
    });
    std::fs::write(&path, format!("{call}\n"))?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    assert_eq!(
        observations.pending_shell_call(&Map::new(), "printf hello"),
        Some(PendingShell::Refused {
            reason: "unattributed pending call blocks every proof: a pending functions.exec \
                     cell's exec_command is not statically readable (computed, repeated in a \
                     loop or callback, or built by a template substitution)"
                .into(),
        })
    );
    Ok(())
}

#[test]
fn running_session_from_unreadable_cell_names_why_it_blocks_the_proof() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    let records = [
        serde_json::json!({"type": "response_item", "payload": {
            "type": "custom_tool_call", "name": "exec", "call_id": "launch",
            "input": "const run = tools[\"exec_\" + \"command\"]; const r = await run({cmd:\"pytest\",workdir:\"/repo\",tty:true,yield_time_ms:1000}); text(r);"
        }}),
        serde_json::json!({"type": "response_item", "payload": {
            "type": "custom_tool_call_output", "call_id": "launch",
            "output": "Script running with cell ID cell-0\nWall time 31.2 seconds\nOutput:\n"
        }}),
        serde_json::json!({"type": "response_item", "payload": {
            "type": "function_call", "name": "wait", "call_id": "wait-0",
            "arguments": "{\"cell_id\": \"cell-0\", \"yield_time_ms\": 30000}"
        }}),
        serde_json::json!({"type": "response_item", "payload": {
            "type": "function_call_output", "call_id": "wait-0",
            "output": [{"type": "input_text", "text": "{\"session_id\": 801, \"output\": \"still running\"}"}]
        }}),
    ];
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    std::fs::write(&path, text)?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    assert_eq!(
        observations.pending_shell_call(&Map::new(), "printf hello"),
        Some(PendingShell::Refused {
            reason: UNREADABLE_CELL.into(),
        })
    );
    Ok(())
}

#[test]
fn missing_session_or_rollout_declines_observations() -> std::io::Result<()> {
    let directory = private_directory()?;
    let row = session(&directory.path().join("unavailable.jsonl"));
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    for row in [None, Some(&row)] {
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, row, &roots);
        let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
        assert_eq!(observations.observed_reasoning_effort(&data), None);
        assert_eq!(observations.command_execution_result(&data), None);
        // Python names a missing rollout (hooks_adapter.py:208-209); only no session at all
        // leaves the proof without a reason.
        let pending = if row.is_some() {
            Some(PendingShell::Refused {
                reason: "rollout unreadable or malformed".into(),
            })
        } else {
            None
        };
        assert_eq!(
            observations.pending_shell_call(&data, "printf hello"),
            pending
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_checkout_path_refuses_pending_workdir() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    let workdir = directory.path().join("checkout");
    std::os::unix::fs::symlink("checkout", &workdir)?;
    let call = serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "exec_command",
            "call_id": "pending-1",
            "arguments": serde_json::json!({"cmd": "printf hello", "workdir": workdir}).to_string()
        }
    });
    std::fs::write(&path, format!("{call}\n"))?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    assert!(matches!(
        observations.pending_shell_call(&Map::new(), "printf hello"),
        Some(PendingShell::Refused { .. })
    ));
    Ok(())
}

#[test]
fn node_delivery_has_no_local_observations() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
    )?;
    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let node = Uuid::from_u128(4);
    let mut row = session(&path);
    row.machine_id = node;
    let observations = SessionCodexObservations::from_session(
        EpochScope::Remote(node),
        MACHINE,
        Some(&row),
        &roots,
    );
    let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
    assert_eq!(observations.observed_reasoning_effort(&data), None);
    assert_eq!(observations.command_execution_result(&data), None);
    assert_eq!(observations.pending_shell_call(&data, "printf hello"), None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn directory_link_declines_rollout_before_parsing() -> std::io::Result<()> {
    let trusted = private_directory()?;
    let outside = private_directory()?;
    let rollout = "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n";
    std::fs::write(trusted.path().join("control.jsonl"), rollout)?;
    std::fs::write(outside.path().join("session.jsonl"), rollout)?;
    let linked = trusted.path().join("linked");
    std::os::unix::fs::symlink(outside.path(), &linked)?;
    let roots = TranscriptRoots {
        transcript_roots: &[trusted.path().to_path_buf()],
        archive_dir: trusted.path(),
    };
    let control = session(&trusted.path().join("control.jsonl"));
    let linked = session(&linked.join("session.jsonl"));
    let observations =
        |row| SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(row), &roots);
    assert!(observations(&control).tail().is_some());
    assert!(observations(&linked).tail().is_none());
    assert_eq!(
        observations(&linked).pending_shell_call(&Map::new(), "printf hello"),
        Some(PendingShell::Refused {
            reason: "rollout unreadable or malformed".into()
        })
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn reads_provider_sessions_directory_inside_private_home() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let home = private_directory()?;
    let root = home.path().join("sessions");
    std::fs::create_dir(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))?;
    let path = root.join("session.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
    )?;
    let roots = TranscriptRoots {
        transcript_roots: &[root],
        archive_dir: home.path(),
    };
    let row = session(&path);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
    assert_eq!(
        observations.observed_reasoning_effort(&Map::new()),
        Some("high".into())
    );
    Ok(())
}

#[test]
fn large_rollout_keeps_completed_and_reasoning_tail_observations() -> std::io::Result<()> {
    let directory = private_directory()?;
    let path = directory.path().join("session.jsonl");
    let mut rollout = std::io::BufWriter::new(std::fs::File::create(&path)?);
    let padding = serde_json::json!({"type": "fixture_padding", "payload": "a".repeat(16_384)});
    let padding = format!("{padding}\n");
    for _ in 0..1024 {
        rollout.write_all(padding.as_bytes())?;
    }
    writeln!(
        rollout,
        "{}",
        serde_json::json!({"type": "turn_context", "payload": {"effort": "medium"}})
    )?;
    writeln!(
        rollout,
        "{}",
        serde_json::json!({
            "type": "event_msg",
            "payload": {"type": "item_completed", "item": {
                "id": "tail-command",
                "type": "CommandExecution",
                "command": ["printf", "tail"],
                "exit_code": 0,
                "aggregated_output": "tail"
            }}
        })
    )?;
    rollout.write_all(b"{")?;
    rollout.flush()?;
    assert!(rollout.get_ref().metadata()?.len() > 16 * 1024 * 1024);

    let roots = TranscriptRoots {
        transcript_roots: &[directory.path().to_path_buf()],
        archive_dir: directory.path(),
    };
    let row = session(&path);
    let values = Map::from_iter([(
        "codex_hook_observations.tail_bytes".into(),
        Value::from(4096),
    )]);
    let observations =
        SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots)
            .with_limits(CodexObservationLimits::from_values(&values));
    let data = Map::from_iter([("tool_use_id".into(), Value::from("tail-command"))]);
    let result = observations.command_execution_result(&data);
    let effort = observations.observed_reasoning_effort(&Map::new());
    assert_eq!(
        (result, effort),
        (
            Some(CommandExecutionResult {
                command: "printf tail".into(),
                cwd: None,
                exit_code: 0,
                success: true,
                output: "tail".into(),
            }),
            Some("medium".into()),
        )
    );
    Ok(())
}
