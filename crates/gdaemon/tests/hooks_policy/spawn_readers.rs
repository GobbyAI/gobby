use super::*;
use gobby_agents::spawn_initial_variables::SpawnVariableReasoning;
use gobby_agents::spawn_prepare::{FreshSpawn, prepare_fresh_spawn};
use gobby_templates::landed_import::{upsert_landed_agent, upsert_landed_rule_file};

const RULE: &str = "fixture-hook-spawn-reader";
const REASON: &str = "The fixture target requires the launch capability.";
const CHILD: &str = "b004a8fb-aca6-4840-a54c-83d2b34d5a81";
const CHILD_EXTERNAL: &str = "fixture-hook-spawn-child";

fn spawn_policy(hub: &Hub) -> Result<AdapterExecutionPort> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        for (project, name, capabilities, spawners) in [
            (None, "default", json!([]), json!(["fixture_launch"])),
            (Some(PROJECT), "default", json!([]), json!([])),
            (
                Some(PROJECT),
                "fixture-restricted",
                json!([]),
                json!(["fixture_launch"]),
            ),
            (
                Some(PROJECT),
                "fixture-spawner",
                json!(["fixture_launch"]),
                json!([]),
            ),
        ] {
            upsert_landed_agent(
                &hub.pool,
                project,
                json!({
                    "type": "agent",
                    "name": name,
                    "description": "A hook test definition",
                    "prompts": {"agent": "A hook test prompt"},
                    "workflows": {"rule_selectors": {"include": ["tag:default"]}},
                    "capabilities": capabilities,
                    "spawner_capabilities": spawners,
                }),
                |_| Vec::new(),
            )
            .await
            .map_err(|error| anyhow!("publish fixture definition {name}: {error:?}"))?;
        }
        upsert_landed_rule_file(
            &hub.pool,
            Some(PROJECT),
            json!({
                "type": "rule",
                "name": RULE,
                "event": "before_tool",
                "tags": ["default"],
                "when": "event.data.get('mcp_server') == 'gobby-agents' \
                    and event.data.get('mcp_tool') == 'spawn_agent' and (\
                    (not operator_session(event.metadata.get('_platform_session_id')) \
                    and not spawn_capabilities_allowed(event.metadata.get('_platform_session_id'), \
                        tool_input.get('agent'), tool_input.get('project_path'), \
                        tool_input.get('parent_session_id'), 'fixture_launch_authority')) \
                    or not spawner_admitted(event.metadata.get('_platform_session_id'), \
                        tool_input.get('agent'), tool_input.get('project_path'), \
                        tool_input.get('parent_session_id')))",
                "effects": [{"type": "block", "reason": REASON}],
            }),
            |_| Vec::new(),
            |_, _| Box::pin(async { true }),
        )
        .await
        .map_err(|error| anyhow!("publish fixture spawn rule: {error:?}"))?;
        Ok::<_, anyhow::Error>(())
    })?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(hub));
    Ok(adapter_execution(context(
        hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?))
}

fn spawn_decision(
    port: &AdapterExecutionPort,
    hub: &Hub,
    session: &str,
    external: &str,
    arguments: Value,
) -> Result<(bool, Option<String>)> {
    let delivery = Delivery::claude(
        "PreToolUse",
        EpochScope::Local,
        json!({
            "session_id": external,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {
                "server_name": "gobby-agents",
                "tool_name": "spawn_agent",
                "arguments": arguments,
            },
        }),
    )
    .source("codex")
    .header(session);
    let outcome = run(port, &delivery)?
        .map_err(|error| anyhow!("the spawn hook delivery failed: {error:?}"))?;
    ensure!(outcome.evaluated, "the native spawn hook did not evaluate");
    let output = outcome.response.get("hookSpecificOutput");
    let text = |key: &str| {
        output
            .and_then(|output| output.get(key))
            .and_then(Value::as_str)
    };
    Ok((
        text("permissionDecision") == Some("deny"),
        text("permissionDecisionReason").map(str::to_owned),
    ))
}

fn project_with_marker(bytes: &[u8]) -> Result<TempDir> {
    let project = TempDir::new()?;
    let metadata = project.path().join(".gobby");
    std::fs::create_dir(&metadata)?;
    std::fs::write(metadata.join("project.json"), bytes)?;
    Ok(project)
}

#[test]
fn native_spawn_reads_explicit_project_and_falls_back_to_parent() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let port = spawn_policy(&hub)?;
    let absent = TempDir::new()?;
    let unreadable = TempDir::new()?;
    std::fs::create_dir_all(unreadable.path().join(".gobby/project.json"))?;
    let malformed = project_with_marker(b"{")?;
    let invalid_utf8 = project_with_marker(b"{\"id\":\"\xff\"}")?;
    let mut oversized_marker = json!({"id": PROJECT}).to_string().into_bytes();
    oversized_marker.resize(1024 * 1024 + 1, b' ');
    let oversized = project_with_marker(&oversized_marker)?;
    let project = PathBuf::from(&hub.project_dir);
    #[cfg(unix)]
    let linked = {
        let linked = TempDir::new()?;
        std::fs::create_dir(linked.path().join(".gobby"))?;
        std::os::unix::fs::symlink(
            project.join(".gobby/project.json"),
            linked.path().join(".gobby/project.json"),
        )?;
        linked
    };
    let rule = format!("Rule enforced by Gobby: [{RULE}]");
    let denied = spawn_decision(
        &port,
        &hub,
        SESSION,
        EXTERNAL,
        json!({"agent": "fixture-restricted", "parent_session_id": SESSION}),
    )?;
    assert_eq!(
        denied,
        (true, Some(format!("{rule}\n{REASON}"))),
        "a genuine policy denial remains"
    );
    let repeated_reason = format!("{rule} (full reason shown earlier this turn — scroll up).");
    let mut mismatches = Vec::new();
    for (name, path, parent, expected_denial) in [
        (
            "explicit project with parent",
            project.as_path(),
            Some(SESSION),
            false,
        ),
        ("explicit project alone", project.as_path(), None, false),
        #[cfg(unix)]
        ("linked project metadata", linked.path(), None, false),
        (
            "missing metadata with parent",
            absent.path(),
            Some(SESSION),
            false,
        ),
        (
            "unreadable metadata with parent",
            unreadable.path(),
            Some(SESSION),
            false,
        ),
        (
            "malformed JSON with parent",
            malformed.path(),
            Some(SESSION),
            false,
        ),
        (
            "invalid UTF-8 with parent",
            invalid_utf8.path(),
            Some(SESSION),
            true,
        ),
        (
            "large valid metadata without parent",
            oversized.path(),
            None,
            false,
        ),
        ("missing metadata without parent", absent.path(), None, true),
    ] {
        let actual = spawn_decision(
            &port,
            &hub,
            SESSION,
            EXTERNAL,
            json!({"agent": "default", "project_path": path, "parent_session_id": parent}),
        )?;
        let expected = (
            expected_denial,
            expected_denial.then_some(repeated_reason.as_str()),
        );
        if (actual.0, actual.1.as_deref()) != expected {
            mismatches.push((name, actual, expected));
        }
    }
    assert!(
        mismatches.is_empty(),
        "spawn project decisions differ: {mismatches:?}"
    );
    Ok(())
}

#[test]
fn native_spawn_reads_the_callers_run() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let port = spawn_policy(&hub)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let child = runtime.block_on(prepare_fresh_spawn(
        &hub.pool,
        &FreshSpawn {
            child_id: uuid(CHILD)?,
            run_id: uuid("b21e8170-4a62-46dd-8a2f-e524085f234a")?,
            external_id: Some(CHILD_EXTERNAL),
            parent_session_id: uuid(SESSION)?,
            project_id: uuid(PROJECT)?,
            machine_id: uuid(HUB)?,
            provider: "codex",
            agent_name: Some("fixture-spawner"),
            spawned_by_agent_id: None,
            workflow_name: None,
            git_branch: None,
            workspace_path: None,
            owns_workspace: false,
            is_local: true,
            sandbox_enabled: false,
            sandbox_policy_hash: None,
            prompt: "A hook test prompt",
            model: None,
            reasoning: SpawnVariableReasoning {
                requested_effort: None,
                effective_effort: None,
                required: false,
                status: "not_requested",
            },
            reasoning_message: None,
            timeout_seconds: None,
            worktree_id: None,
            clone_id: None,
            claimed_session_id: None,
            task_lease: None,
            initial_variables: &Map::from_iter([
                ("_agent_type".into(), json!("fixture-spawner")),
                ("_agent_blocked_tools".into(), json!([])),
                ("_agent_blocked_mcp_tools".into(), json!([])),
            ]),
            resume_metadata: None,
        },
    ))?;
    assert_eq!(
        child.child.id,
        uuid(CHILD)?,
        "the product writer seeded the caller"
    );
    let decision = spawn_decision(
        &port,
        &hub,
        CHILD,
        CHILD_EXTERNAL,
        json!({"agent": "fixture-restricted", "parent_session_id": CHILD}),
    )?;
    assert_eq!(
        decision,
        (false, None),
        "the bound run supplies the spawned caller's authority"
    );
    Ok(())
}
