//! Host reads made by the composed dormant rule pass.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::path_host::HubPathFacts;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, adapter_execution, rule_pass};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome};
use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::DeferredProxyHook;
use postgres::fallible_iterator::FallibleIterator;
use serde_json::{Map, Value, json};

use super::{
    Frames, GATEWAY_TOOL, MCP_SERVER, context, run, seams, seams_with_config, seed_rule,
    session_variables, tool,
};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

fn seed_empty_session_variables(hub: &Hub) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, '{}'::jsonb)",
        &[&SESSION],
    )?;
    Ok(())
}

#[test]
fn rule_pass_lends_stop_analysis_to_the_stop_rule() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_empty_session_variables(&hub)?;
    seed_rule(
        &hub,
        "fixture-policy-stop-control",
        10,
        json!({"event": "stop",
            "effects": [{"type": "set_variable", "variable": "fixture_stop_ran", "value": true}],
        }),
    )?;
    seed_rule(
        &hub,
        "fixture-policy-stop-analysis",
        20,
        json!({"event": "stop", "when": "found_work_shirk == False",
            "effects": [{"type": "set_variable", "variable": "fixture_clean_stop", "value": true}],
        }),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "last_assistant_message": "The requested update is complete.",
    });
    let delivery = Delivery::claude("stop", EpochScope::Local, input).header(SESSION);
    run(&port, &delivery)?
        .map_err(|error| anyhow!("the Stop policy was unavailable: {error:?}"))?;
    let variables = session_variables(&hub)?;
    assert_eq!(
        variables.get("fixture_stop_ran"),
        Some(&json!(true)),
        "the Stop pass ran an unconditional rule",
    );
    assert_eq!(
        variables.get("fixture_clean_stop"),
        Some(&json!(true)),
        "the Stop rule observes the analyzer's clean fact",
    );
    Ok(())
}

/// An AGY session whose latest turn ends with a failed `cargo test`, and a Stop rule that blocks
/// on it. Returns the path facts that lend the transcript.
fn seed_failed_validation(hub: &Hub) -> Result<HubPathFacts> {
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    seed_empty_session_variables(hub)?;
    let project = Path::new(&hub.project_dir).canonicalize()?;
    let root = hub.home.canonicalize()?;
    let transcript_dir = root.join(".claude/projects/fixture");
    std::fs::create_dir_all(&transcript_dir)?;
    let transcript = transcript_dir.join("transcript_full.jsonl");
    let at = chrono::Utc::now().to_rfc3339();
    let entries = [
        json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": &at,
               "step_index": 0, "content": "Validate the fixture"}),
        json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "created_at": &at,
               "step_index": 1, "tool_calls": [{"name": "write_to_file", "args": {"path": "blocked"}}]}),
        json!({"source": "MODEL", "type": "TOOL_RESULT", "created_at": &at,
               "step_index": 2, "status": "ERROR", "content": "The fixture write was denied"}),
        json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "created_at": &at,
               "step_index": 3, "tool_calls": [{"name": "run_command", "args": {"command": "cargo test"}}]}),
        json!({"source": "MODEL", "type": "TOOL_RESULT", "created_at": &at,
               "step_index": 4, "status": "ERROR", "content": "The command exited with code 1."}),
    ];
    let lines: Vec<_> = entries.iter().map(Value::to_string).collect();
    std::fs::write(&transcript, lines.join("\n") + "\n")?;
    let mut conn = connect_readwrite_without_grant(hub.database.url())?;
    conn.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&uuid(HUB)?, &uuid(PROJECT)?, &project.to_str()],
    )?;
    conn.execute(
        "UPDATE sessions SET transcript_path = $1 WHERE id = $2",
        &[&transcript.to_str(), &uuid(SESSION)?],
    )?;
    seed_rule(
        hub,
        "fixture-stop-validation-block",
        30,
        json!({"event": "stop",
            "when": "terminal_validation_failure and terminal_validation_failure_commands == ['cargo test']",
            "effects": [{"type": "block", "reason": "Fixture cargo test failed"}],
        }),
    )?;
    Ok(HubPathFacts {
        home: root.clone(),
        gobby_home: root.clone(),
        claude_config_home: root.join(".claude"),
        temp_dir: root.clone(),
        cwd: root,
        environment: HostEnvironment::new([]),
    })
}

/// Whether the Stop rule blocked on the failed `cargo test` under the published `values`, and
/// the log of that pass.
fn stop_under_settings(values: Value) -> Result<(bool, String)> {
    let hub = Hub::new(Some(HUB))?;
    let paths = seed_failed_validation(&hub)?;
    stop_in(&hub, paths, values)
}

/// [`stop_under_settings`] for a session whose folder is a linked worktree of the project.
fn stop_in_a_worktree(values: Value) -> Result<(bool, String)> {
    let hub = Hub::new(Some(HUB))?;
    let paths = seed_failed_validation(&hub)?;
    let primary = tempfile::tempdir()?;
    let worktree = Path::new(&hub.project_dir).canonicalize()?;
    let mut conn = connect_readwrite_without_grant(hub.database.url())?;
    conn.execute(
        "UPDATE project_checkouts SET root_path = $1 WHERE machine_id = $2 AND project_id = $3",
        &[
            &primary.path().canonicalize()?.to_str(),
            &uuid(HUB)?,
            &uuid(PROJECT)?,
        ],
    )?;
    conn.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                base_branch, status, last_activity_at, workspace_role)
         VALUES (gen_random_uuid(), $1, $2, 'fixture', $3, 'main', 'active', now(), 'task')",
        &[&uuid(PROJECT)?, &uuid(HUB)?, &worktree.to_str()],
    )?;
    stop_in(&hub, paths, values)
}

fn stop_in(hub: &Hub, paths: HubPathFacts, values: Value) -> Result<(bool, String)> {
    let (_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values.as_object().cloned().unwrap_or_default()),
    });
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            hub_paths: Some(paths),
            ..seams_with_config(hub, config)
        },
    );
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let port = adapter_execution(context(hub, &frames, &worker, passes.hook)?);
    let stop = super::fifo_delivery(hub, "agy", "Stop", SESSION);
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(Mutex::new(log.reopen()?))
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || run(&port, &stop))?
        .map_err(|error| anyhow!("the AGY Stop policy was unavailable: {error:?}"))?;
    let blocked = outcome.response.get("decision") == Some(&json!("continue"));
    Ok((blocked, std::fs::read_to_string(log.path())?))
}

#[test]
fn the_stop_reads_the_published_validation_settings() -> Result<()> {
    let (blocked, _) = stop_under_settings(json!({}))?;
    ensure!(blocked, "the default settings recognize cargo test");
    let (blocked, _) = stop_under_settings(json!({"validation_detection.enabled": false}))?;
    ensure!(!blocked, "disabled detection finds no validation failure");
    Ok(())
}

/// A block rule also blocks when its condition cannot be read, so the log tells the two apart.
#[test]
fn a_stop_in_a_linked_worktree_reads_its_validation_evidence() -> Result<()> {
    let (blocked, log) = stop_in_a_worktree(json!({}))?;
    ensure!(blocked, "the failed cargo test still blocks");
    ensure!(
        !log.contains("rule condition failed"),
        "the rule read the failure instead of an unknown fact: {log}"
    );
    let (blocked, log) = stop_in_a_worktree(json!({"validation_detection.enabled": false}))?;
    ensure!(!blocked, "a stop without a validation failure ends: {log}");
    Ok(())
}

#[test]
fn a_stop_blocks_and_logs_why_while_the_project_settings_cannot_be_trusted() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let paths = seed_failed_validation(&hub)?;
    let recovery = Path::new(&hub.project_dir).join(".gobby/.project-update-recovery");
    std::fs::write(recovery, "")?;
    let (blocked, log) = stop_in(&hub, paths, json!({"validation_detection.enabled": false}))?;
    ensure!(blocked, "an unread fact blocks");
    ensure!(
        log.matches("gobby.workflows: Stop analysis project metadata read refused")
            .count()
            == 1,
        "one line under a logged target names the reason: {log}"
    );
    Ok(())
}

#[test]
fn a_stop_uses_the_default_settings_when_project_json_is_malformed() -> Result<()> {
    for (values, expected) in [
        (json!({}), true),
        (json!({"validation_detection.enabled": false}), false),
    ] {
        let hub = Hub::new(Some(HUB))?;
        let paths = seed_failed_validation(&hub)?;
        let marker = Path::new(&hub.project_dir).join(".gobby/project.json");
        std::fs::write(marker, "{fixture-malformed-content")?;
        let (blocked, log) = stop_in(&hub, paths, values)?;
        ensure!(
            blocked == expected,
            "only the failed cargo test blocks: {log}"
        );
        ensure!(
            !log.contains("rule condition failed"),
            "the rule read its facts: {log}"
        );
        ensure!(
            log.matches("Project settings not used; Stop uses the validation defaults")
                .count()
                == 1,
            "one line names the reason: {log}"
        );
        ensure!(
            !log.contains("fixture-malformed-content"),
            "the file's content stays out of the log"
        );
    }
    Ok(())
}

#[test]
fn an_invalid_validation_setting_is_logged_and_keeps_the_stop_evidence() -> Result<()> {
    let (blocked, log) =
        stop_under_settings(json!({"validation_detection.enabled": "fixture-invalid-value"}))?;
    ensure!(blocked, "the default settings still find the failure");
    ensure!(
        log.matches("Published validation_detection settings are invalid; Stop uses the defaults")
            .count()
            == 1,
        "one fixed line names the invalid setting"
    );
    ensure!(
        !log.contains("fixture-invalid-value"),
        "the stored value stays out of the log"
    );
    Ok(())
}

#[test]
fn agy_post_invocation_binds_clean_stop_facts() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let paths = seed_failed_validation(&hub)?;
    seed_rule(
        &hub,
        "fixture-model-boundary-defaults",
        10,
        json!({"event": "after_agent",
            "when": "found_work_shirk == False and found_work_shirk_confirmed == False \
                     and terminal_validation_failure == False \
                     and not terminal_validation_failure_commands and unclaimed_found_work == False",
            "effects": [{"type": "set_variable", "variable": "fixture_clean_boundary", "value": true}],
        }),
    )?;
    seed_rule(
        &hub,
        "fixture-model-boundary-block",
        20,
        json!({"event": "after_agent", "when": "found_work_shirk or terminal_validation_failure",
            "effects": [{"type": "block", "reason": "Fixture stop analysis found a failure"}],
        }),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            hub_paths: Some(paths),
            ..seams(&hub)
        },
    );
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let delivery = super::fifo_delivery(&hub, "agy", "PostInvocation", SESSION);
    let outcome = run(&port, &delivery)?
        .map_err(|error| anyhow!("the AGY model boundary policy was unavailable: {error:?}"))?;
    assert!(outcome.response.get("terminationBehavior").is_none());
    let variables = session_variables(&hub)?;
    assert_eq!(
        variables.get("fixture_clean_boundary"),
        Some(&json!(true)),
        "the AGY PostInvocation rule can read all clean boundary facts",
    );
    assert!(!variables.contains_key("_found_work_analysis_cache_key"));
    let stop = super::fifo_delivery(&hub, "agy", "Stop", SESSION);
    let outcome = run(&port, &stop)?
        .map_err(|error| anyhow!("the AGY Stop policy was unavailable: {error:?}"))?;
    assert_eq!(outcome.response.get("decision"), Some(&json!("continue")));
    assert_eq!(
        outcome.response.get("reason"),
        Some(&json!(
            "Rule enforced by Gobby: [fixture-stop-validation-block]\nFixture cargo test failed"
        ))
    );
    Ok(())
}

#[test]
fn agy_runs_turn_end_rules_at_stop_only() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    seed_empty_session_variables(&hub)?;
    seed_rule(
        &hub,
        "fixture-generic-turn-end",
        10,
        json!({"event": "turn_end",
            "effects": [{"type": "set_variable", "variable": "fixture_turn_end", "value": true}],
        }),
    )?;
    seed_rule(
        &hub,
        "fixture-explicit-model-boundary",
        20,
        json!({"event": "after_agent",
            "effects": [{"type": "block", "reason": "Fixture explicit model boundary block"}],
        }),
    )?;
    let policy = seams(&hub);
    let tools = policy.inline_tools.clone();
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, policy);
    let port = adapter_execution(super::context_with_receipts(&hub, passes.hook, &tools)?);
    let boundary = Delivery::claude(
        "PostInvocation",
        EpochScope::Local,
        json!({"conversationId": EXTERNAL, "workspacePaths": [hub.project_dir],
               "machine_id": HUB, "executionNum": 1}),
    )
    .source("agy")
    .header(SESSION)
    .envelope(super::AGY_ENVELOPE);
    let outcome = run(&port, &boundary)?
        .map_err(|error| anyhow!("the AGY model boundary policy was unavailable: {error:?}"))?;
    assert!(
        !session_variables(&hub)?.contains_key("fixture_turn_end"),
        "the turn_end rule must wait for AGY Stop",
    );
    assert_eq!(
        outcome.response.get("terminationBehavior"),
        Some(&json!("force_continue")),
        "an explicit after_agent block can still continue AGY",
    );
    let stop = super::fifo_delivery(&hub, "agy", "Stop", SESSION)
        .envelope("n-1767225600000-fixture-agy-stop");
    run(&port, &stop)?
        .map_err(|error| anyhow!("the AGY Stop policy was unavailable: {error:?}"))?;
    assert_eq!(
        session_variables(&hub)?.get("fixture_turn_end"),
        Some(&json!(true))
    );
    Ok(())
}

#[test]
fn rule_pass_lends_the_hub_scratch_root_to_a_path_condition() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let base = tempfile::tempdir()?;
    let base_dir = base.path().canonicalize()?;
    let temp_dir = base_dir.join("scratch");
    std::fs::create_dir(&temp_dir)?;
    seed_rule(
        &hub,
        "fixture-policy-scratch-root",
        10,
        json!({"event": "before_tool", "mandatory": true,
            "when": "not temp_scratchpad_write(event.data, tool_input)",
            "effects": [{"type": "block", "reason": "outside the fixture scratch root"}]}),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            hub_paths: Some(HubPathFacts {
                home: base_dir.join("home"),
                gobby_home: base_dir.join("gobby"),
                claude_config_home: base_dir.join("claude"),
                temp_dir: temp_dir.clone(),
                cwd: base_dir,
                environment: HostEnvironment::new([]),
            }),
            ..seams(&hub)
        },
    );
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let outside = "/fixture-outside-scratch/note.md".into();
    for (path, denied) in [(outside, true), (temp_dir.join("note.md"), false)] {
        let mut payload = tool("Write", &hub);
        payload["tool_input"] = json!({"file_path": path, "content": "fixture"});
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, payload).header(SESSION);
        let outcome = run(&port, &delivery)?
            .map_err(|error| anyhow!("the scratch policy was unavailable: {error:?}"))?;
        assert!(outcome.evaluated, "the scratch rule evaluated");
        assert_permission(
            &outcome.response,
            denied,
            format_args!("scratch path {}", path.display()),
        );
    }
    Ok(())
}

#[test]
fn rule_pass_reads_the_selected_tasks_commit_presence() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let linked = "6235b4a6-fceb-4d53-8a4e-78de9e7d87de";
    let unlinked = "1d2cab5b-fb8a-4204-9809-4f78ca72a9c3";
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO tasks (id, project_id, title, commits) VALUES
         ($1::text::uuid, $3::text::uuid, 'linked fixture', $4::text::jsonb),
         ($2::text::uuid, $3::text::uuid, 'unlinked fixture', '[]'::jsonb)",
        &[
            &linked,
            &unlinked,
            &PROJECT,
            &json!(["0123456789abcdef0123456789abcdef01234567"]).to_string(),
        ],
    )?;
    let variables = json!({
        "claimed_tasks": {(linked): "#73", (unlinked): "#74"},
        "task_edited_files": {(linked): ["first.txt"], (unlinked): ["second.txt"]},
    });
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&SESSION, &variables.to_string()],
    )?;
    drop(admin);
    seed_rule(
        &hub,
        "fixture-policy-linked-commit",
        10,
        json!({"event": "before_tool", "when": "target_task_has_edits and not target_task_has_commits",
            "effects": [{"type": "block", "reason": "edited task has no linked commit"}]}),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);

    for (task, denied) in [(unlinked, true), (linked, false)] {
        let mut payload = tool("mcp__gobby-tasks__close_task", &hub);
        payload["tool_input"] = json!({"task_id": task});
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, payload).header(SESSION);
        let outcome = run(&port, &delivery)?
            .map_err(|error| anyhow!("the task policy was unavailable: {error:?}"))?;
        assert!(outcome.evaluated, "the task policy evaluated {task}");
        assert_permission(
            &outcome.response,
            denied,
            format_args!("commit presence for task {task}"),
        );
    }
    Ok(())
}

#[test]
fn rule_pass_reads_dirty_ownership_in_the_admitted_checkout() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let owner = "2ef96b1d-b810-48ca-88ab-a1db929e26d4";
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(owner, "fixture-edit-owner", HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &hub.project_dir],
    )?;
    admin.execute(
        "UPDATE sessions SET status = 'active', seq_num = 721 WHERE id = $1::text::uuid",
        &[&owner],
    )?;
    let variables = json!({"session_dirty_files": ["fixture-dirty.txt"]});
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&owner, &variables.to_string()],
    )?;
    drop(admin);
    ensure!(
        Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&hub.project_dir)
            .status()?
            .success(),
        "initialize the fixture checkout",
    );
    let dirty = Path::new(&hub.project_dir).join("fixture-dirty.txt");
    std::fs::write(&dirty, "staged")?;
    ensure!(
        Command::new("git")
            .args(["add", "--", "fixture-dirty.txt"])
            .current_dir(&hub.project_dir)
            .status()?
            .success(),
        "stage the fixture file",
    );
    std::fs::write(&dirty, "dirty")?;
    seed_rule(
        &hub,
        "fixture-policy-dirty-ownership",
        10,
        json!({"event": "before_tool", "when": "foreign_dirty_edit_conflict",
            "effects": [{"type": "block", "reason": "{{ foreign_dirty_edit_conflict }}"}]}),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    for (file, denied) in [("fixture-dirty.txt", true), ("fixture-clean.txt", false)] {
        let mut payload = tool("Write", &hub);
        payload["tool_input"] = json!({"file_path": file, "content": "replacement"});
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, payload).header(SESSION);
        let outcome = run(&port, &delivery)?
            .map_err(|error| anyhow!("the ownership policy was unavailable: {error:?}"))?;
        assert!(outcome.evaluated);
        assert_permission(
            &outcome.response,
            denied,
            format_args!("ownership of {file}"),
        );
        if denied {
            let reason = outcome
                .response
                .get("hookSpecificOutput")
                .and_then(|output| output.get("permissionDecisionReason"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert!(
                reason.contains(file) && reason.contains("hook-execution-hub#721"),
                "deny iteration for ownership of {file}: {reason}"
            );
        }
    }
    Ok(())
}

#[test]
fn rule_pass_releases_only_clean_paths_after_git_in_a_linked_checkout() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let main = Path::new(&hub.project_dir).canonicalize()?;
    let temp = tempfile::tempdir()?;
    let linked = temp.path().canonicalize()?.join("linked");
    let linked_text = linked.to_string_lossy();
    let git = |root: &Path, args: &[&str]| -> Result<()> {
        let result = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()?;
        ensure!(result.status.success(), "fixture git {args:?}: {result:?}");
        Ok(())
    };
    git(&main, &["init", "--quiet", "--initial-branch=main"])?;
    for path in ["committed.txt", "uncommitted.txt"] {
        std::fs::write(main.join(path), "base\n")?;
    }
    git(&main, &["add", "--", "committed.txt", "uncommitted.txt"])?;
    git(&main, &["commit", "-qm", "initial"])?;
    git(&main, &["worktree", "add", "-qb", "fixture", &linked_text])?;
    std::fs::write(linked.join("committed.txt"), "to commit\n")?;
    std::fs::write(linked.join("uncommitted.txt"), "still dirty\n")?;
    std::fs::write(main.join("committed.txt"), "a separate dirty edit\n")?;

    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let main_text = main.to_string_lossy();
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&uuid(HUB)?, &uuid(PROJECT)?, &main_text.as_ref()],
    )?;
    admin.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                base_branch, status, last_activity_at, workspace_role)
         VALUES (gen_random_uuid(), $1, $2, 'fixture', $3, 'main', 'active', now(), 'task')",
        &[&uuid(PROJECT)?, &uuid(HUB)?, &linked_text.as_ref()],
    )?;
    let task = "4f3f2067-9008-4af5-b3c2-f7e2c64189bf";
    let history = json!({(task): ["committed.txt", "uncommitted.txt"]});
    let variables = json!({
        "session_dirty_files": ["committed.txt", "uncommitted.txt"],
        "session_dirty_file_checkouts": {
            (linked_text.as_ref()): ["committed.txt", "uncommitted.txt"],
            (main_text.as_ref()): ["committed.txt"],
        },
        "task_edited_files": history,
    });
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)
         ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
        &[&SESSION, &variables.to_string()],
    )?;
    drop(admin);
    seed_rule(
        &hub,
        "fixture-policy-git-completion",
        10,
        json!({"event": "after_tool", "effects": [
            {"type": "set_variable", "variable": "fixture_git_completion", "value": true},
        ]}),
    )?;

    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let mut payload = tool("Bash", &hub);
    payload["cwd"] = json!(linked_text);
    payload["tool_use_id"] = json!("fixture-linked-commit");
    payload["tool_input"] = json!({"command": "git commit -m fixture -- committed.txt"});
    let before =
        Delivery::claude("pre-tool-use", EpochScope::Local, payload.clone()).header(SESSION);
    let outcome = run(&port, &before)?.map_err(|error| anyhow!("commit admission: {error:?}"))?;
    assert_permission(&outcome.response, false, format_args!("fixture commit"));
    git(
        &linked,
        &["commit", "-qm", "fixture", "--", "committed.txt"],
    )?;
    payload["hook_event_name"] = json!("PostToolUse");
    payload["tool_response"] = json!({"exit_code": 0});
    let after = Delivery::claude("post-tool-use", EpochScope::Local, payload).header(SESSION);
    run(&port, &after)?.map_err(|error| anyhow!("commit completion: {error:?}"))?;

    let variables = session_variables(&hub)?;
    assert_eq!(
        variables.get("fixture_git_completion"),
        Some(&json!(true)),
        "the native after-tool rule ran"
    );
    let checkouts = &variables["session_dirty_file_checkouts"];
    assert_eq!(checkouts[linked_text.as_ref()], json!(["uncommitted.txt"]));
    assert_eq!(checkouts[main_text.as_ref()], json!(["committed.txt"]));
    assert_eq!(variables["task_edited_files"], history);
    Ok(())
}

#[test]
fn rule_pass_reads_live_owners_once_per_before_tool() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let owner = "2ef96b1d-b810-48ca-88ab-a1db929e26d4";
    let task = "2ef96b1d-b810-48ca-88ab-a1db929e26d5";
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(owner, "fixture-edit-owner", HUB, "claude", PROJECT)?;
    let root = Path::new(&hub.project_dir).canonicalize()?;
    let nested = root.join("nested");
    std::fs::create_dir(&nested)?;
    for (checkout, path) in [(&root, "first.txt"), (&nested, "second.txt")] {
        ensure!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(checkout)
                .status()?
                .success(),
            "initialize fixture checkout"
        );
        std::fs::write(checkout.join(path), "staged")?;
        ensure!(
            Command::new("git")
                .args(["add", "--", path])
                .current_dir(checkout)
                .status()?
                .success(),
            "stage fixture path"
        );
        std::fs::write(checkout.join(path), "dirty")?;
    }
    std::fs::write(root.join("mine.txt"), "hello\n")?;
    let root = root.to_str().expect("UTF-8 fixture root");
    let nested = nested.to_str().expect("UTF-8 fixture root");
    let current = json!({
        "active_task_id": task,
        "claimed_tasks": {(task): "#1"},
        "session_dirty_files": ["mine.txt"],
        "session_unclaimed_edits": {(root): {"mine.txt": {
            "digest": "ce013625030ba8dba906f756967f9e9ca394464a"
        }}}
    });
    let foreign = json!({
        "session_dirty_files": ["first.txt", "second.txt"],
        "session_dirty_file_checkouts": {(root): ["first.txt"], (nested): ["second.txt"]}
    });
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &root],
    )?;
    admin.execute(
        "UPDATE sessions SET status = 'active', seq_num = 721 WHERE id = $1::text::uuid",
        &[&owner],
    )?;
    admin.execute(
        "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
         VALUES ($1::text::uuid, $2::text::uuid, 'Fixture claim', 1, $3::text::uuid)",
        &[&task, &PROJECT, &SESSION],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::jsonb), ($3::text::uuid, $4::jsonb)",
        &[&SESSION, &current, &owner, &foreign],
    )?;
    // Exactly one eligible foreign session and one ownership default. Observe the
    // statement through the default it reads, including reads on different pool clients.
    admin.batch_execute(
        "
        INSERT INTO session_variable_defaults (id, name, default_value)
        VALUES (gen_random_uuid(), 'session_dirty_files', '[]');
        ALTER TABLE session_variable_defaults RENAME TO fixture_variable_defaults;
        CREATE FUNCTION fixture_count_owner_read(value jsonb) RETURNS jsonb
        LANGUAGE plpgsql VOLATILE AS $$
        BEGIN
            IF position('s.id IS DISTINCT FROM' in current_query()) > 0 THEN
                PERFORM pg_notify('fixture_owner_read', gen_random_uuid()::text);
            END IF;
            RETURN value;
        END;
        $$;
        CREATE VIEW session_variable_defaults AS
        SELECT id, project_id, name, description, enabled, enabled_pinned,
               fixture_count_owner_read(default_value) AS default_value, source,
               tags, deleted_at, created_at, updated_at
        FROM fixture_variable_defaults;
        LISTEN fixture_owner_read;
    ",
    )?;
    seed_rule(
        &hub,
        "fixture-count-live-owners",
        10,
        json!({"event": "before_tool", "when": "foreign_staged_commit_conflict",
            "effects": [{"type": "block", "reason": "{{ foreign_staged_commit_conflict }}"}]}),
    )?;

    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let mut observations = Vec::new();
    for (case, command) in [
        (
            "staged and matching unclaimed",
            "git commit -- first.txt mine.txt",
        ),
        (
            "multiple roots",
            "git commit -- first.txt && git -C nested commit -- second.txt",
        ),
    ] {
        let mut payload = tool("Bash", &hub);
        payload["tool_input"] = json!({"command": command});
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, payload).header(SESSION);
        let outcome = run(&port, &delivery)?
            .map_err(|error| anyhow!("the ownership policy was unavailable: {error:?}"))?;
        assert!(outcome.evaluated);
        assert_permission(&outcome.response, true, format_args!("{case}"));
        let reason = &outcome.response["hookSpecificOutput"]["permissionDecisionReason"];
        let reason = reason.as_str().expect("ownership refusal reason");
        assert!(reason.contains("first.txt"), "{case}: {reason}");
        if case == "multiple roots" {
            assert!(reason.contains("second.txt"), "{case}: {reason}");
        }
        let count = admin
            .notifications()
            .timeout_iter(Duration::from_millis(100))
            .count()?;
        observations.push((case, count));
        // The second delivery isolates the multi-root path without the unclaimed case.
        admin.execute(
            "UPDATE session_variables SET variables = '{}'::jsonb WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?;
    }
    assert_eq!(
        observations,
        [("staged and matching unclaimed", 1), ("multiple roots", 1)]
    );
    Ok(())
}

fn assert_permission(
    response: &Map<String, Value>,
    denied: bool,
    iteration: std::fmt::Arguments<'_>,
) {
    let decision = response
        .get("hookSpecificOutput")
        .and_then(|output| output.get("permissionDecision"))
        .and_then(Value::as_str);
    if denied {
        assert_eq!(
            decision,
            Some("deny"),
            "deny iteration for {iteration}: {response:?}"
        );
    } else {
        assert_eq!(
            response.get("continue"),
            Some(&Value::Bool(true)),
            "allow iteration for {iteration}: {response:?}",
        );
        assert_ne!(
            decision,
            Some("deny"),
            "allow iteration for {iteration}: {response:?}"
        );
    }
}

#[test]
fn gateway_observes_a_pending_provider_context_until_completion() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_empty_session_variables(&hub)?;
    seed_rule(
        &hub,
        "fixture-policy-pending-context",
        10,
        json!({"event": "before_tool",
            "when": "event.metadata.get('_mcp_proxy_duplicate_before_tool') == True",
            "effects": [{"type": "set_variable", "variable": "fixture_pending_seen", "value": true}],
        }),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    let call = CanonicalCall {
        server: MCP_SERVER.into(),
        tool: GATEWAY_TOOL.into(),
        arguments: Map::from_iter([("fixture".into(), json!("matched"))]),
    };
    let mut payload = tool("mcp__gobby__call_tool", &hub);
    payload["tool_use_id"] = json!("fixture-tool-use");
    payload["tool_input"] = json!({
        "server_name": MCP_SERVER, "tool_name": GATEWAY_TOOL, "arguments": call.arguments,
    });
    let before = Delivery::claude("pre-tool-use", EpochScope::Local, payload.clone());
    let outcome = run(&port, &before.header(SESSION))?
        .map_err(|error| anyhow!("the provider pass was unavailable: {error:?}"))?;
    assert!(outcome.evaluated);
    assert_eq!(session_variables(&hub)?.get("fixture_pending_seen"), None);
    let unrelated = CanonicalCall {
        server: call.server.clone(),
        tool: call.tool.clone(),
        arguments: Map::from_iter([("fixture".into(), json!("unrelated"))]),
    };
    assert_eq!(
        runtime.block_on(passes.gateway.before(&caller, &unrelated)),
        Ok(PolicyOutcome::Allow),
    );
    assert_eq!(session_variables(&hub)?.get("fixture_pending_seen"), None);
    assert_eq!(
        runtime.block_on(passes.gateway.before(&caller, &call)),
        Ok(PolicyOutcome::Allow),
    );
    assert_eq!(
        session_variables(&hub)?.get("fixture_pending_seen"),
        Some(&json!(true)),
        "the gateway identifies the matching pending provider context",
    );

    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE session_variables SET variables = variables - 'fixture_pending_seen'
         WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    drop(admin);
    payload["hook_event_name"] = json!("PostToolUse");
    payload["tool_response"] = json!({"fixture": "completed"});
    let after = Delivery::claude("post-tool-use", EpochScope::Local, payload);
    run(&port, &after.header(SESSION))?
        .map_err(|error| anyhow!("the provider completion was unavailable: {error:?}"))?;
    assert_eq!(
        runtime.block_on(passes.gateway.before(&caller, &call)),
        Ok(PolicyOutcome::Allow),
    );
    assert_eq!(
        session_variables(&hub)?.get("fixture_pending_seen"),
        None,
        "a completed provider context no longer marks a duplicate",
    );
    Ok(())
}

#[derive(Default)]
struct ProxyDirectories(Mutex<Vec<Option<String>>>);

impl ProxyHooks for ProxyDirectories {
    fn run<'a>(
        &'a self,
        _: &'a [DeferredProxyHook],
        _: &'a Map<String, Value>,
        context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        self.0
            .lock()
            .expect("record the proxy working directory")
            .push(context.cwd.map(str::to_owned));
        Box::pin(async { Ok(ProxyResult::Unchanged) })
    }
}

#[test]
fn gateway_lends_the_registered_checkout_cwd() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let overlay_dir = tempfile::tempdir()?;
    let init = Command::new("git")
        .args(["init", "--quiet"])
        .arg(overlay_dir.path())
        .status()?;
    ensure!(init.success(), "git init of fixture overlay failed: {init}");
    let overlay = overlay_dir
        .path()
        .canonicalize()?
        .to_string_lossy()
        .into_owned();
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &hub.project_dir],
    )?;
    admin.execute(
        "INSERT INTO worktrees (id, machine_id, project_id, worktree_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4)",
        &[
            &"078178a2-5232-4e23-9b03-787aa3e9d0f1",
            &HUB,
            &PROJECT,
            &overlay,
        ],
    )?;
    seed_rule(
        &hub,
        "fixture-policy-proxy-cwd",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "proxy_hook", "handler": "fixture-proxy-cwd"},
        ]}),
    )?;
    let directories = Arc::new(ProxyDirectories::default());
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            proxies: directories.clone(),
            ..seams(&hub)
        },
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    let call = CanonicalCall {
        server: MCP_SERVER.into(),
        tool: GATEWAY_TOOL.into(),
        arguments: Map::new(),
    };
    for workspace in [&hub.project_dir, &overlay] {
        admin.execute(
            "UPDATE sessions SET workspace_path = $2 WHERE id = $1::text::uuid",
            &[&SESSION, workspace],
        )?;
        assert_eq!(
            runtime.block_on(passes.gateway.before(&caller, &call)),
            Ok(PolicyOutcome::Allow),
        );
    }
    assert_eq!(
        *directories
            .0
            .lock()
            .expect("read the proxy working directories"),
        [Some(hub.project_dir.clone()), Some(overlay)],
    );
    Ok(())
}
