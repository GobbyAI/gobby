use std::path::Path;

use super::*;
use crate::front_door::hook_execution::UnboundCheckoutBackend;
use crate::hook_definition_reads::hook_definition_reads;
use crate::hook_dispatch_composition::tests::{Release, native_receipt_lifecycle};
use crate::hook_edit_owners::{HookEditOwner, HookEditScope};
use crate::hook_fact_reads::HookFactReads;
use crate::hook_handlers::test_support::logged;
use gobby_workflows::{
    engine::{
        compiled::HubRuleSource,
        driver::{DeliveryOwnership, DriverInput, PassProject, RuleDriver, SessionBinding},
        native_driver::{NativeRuleDriver, OwnedHubDriverStore},
        tool_class::ToolClassPolicy,
    },
    event::{HookDecision, HookResponse},
};

async fn next_edit(
    fixture: &Fixture,
    source: SessionSource,
    path: &str,
) -> anyhow::Result<HookResponse> {
    let edit = event(
        fixture,
        source,
        json!({
            "tool_name": "Edit", "canonical_tool_kind": "write",
            "canonical_file_paths": [path], "canonical_edit_file_paths": [path],
            "tool_input": {"file_path": path}
        }),
    )?;
    evaluate_before_tool(fixture, edit, "next-edit").await
}

async fn evaluate_before_tool(
    fixture: &Fixture,
    mut event: HookEvent,
    execution_id: &str,
) -> anyhow::Result<HookResponse> {
    let root = fixture.root()?;
    let source = event.source;
    event.event_type = HookEventType::BeforeTool;
    event
        .data
        .insert("verification_execution_id".into(), json!(execution_id));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let reads = HookFactReads::new(
        Arc::clone(&fixture.pool),
        EpochScope::Local,
        PROJECT,
        OWNER,
        Some(MACHINE),
        deadline,
        || UnboundCheckoutBackend,
    );
    let driver = NativeRuleDriver::new(
        HubRuleSource::new(Arc::clone(&fixture.pool)),
        OwnedHubDriverStore::new(Arc::clone(&fixture.pool), MACHINE),
        hook_definition_reads(Arc::clone(&fixture.pool)),
        native_receipt_lifecycle(),
    );
    let outcome = driver
        .evaluate(DriverInput {
            event: &mut event,
            supports_model_context: false,
            session_id: Some(OWNER),
            session_binding: Some(SessionBinding {
                session_id: OWNER,
                machine_id: MACHINE,
                project_id: PROJECT,
                source: source.as_str().into(),
                external_id: "attribution-owner".into(),
                agent_matches: false,
            }),
            project: PassProject::Project(PROJECT),
            checkout_origin: EpochScope::Local,
            tool_classes: &ToolClassPolicy::default(),
            deadline,
            admission: &mut Release,
            ownership: Some(DeliveryOwnership {
                reads: &reads,
                project_path: root.to_owned(),
            }),
            session_queries: None,
            task_queries: None,
        })
        .await
        .map_err(|error| anyhow::anyhow!("{execution_id} evaluation failed: {error:?}"))?;
    Ok(outcome.response)
}

async fn register_linked_checkout(
    fixture: &Fixture,
    source: SessionSource,
    main: &Path,
) -> anyhow::Result<()> {
    let git = |args: &[&str]| -> anyhow::Result<()> {
        let status = Command::new("git")
            .current_dir(main)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // The fixture's task selection starts at epoch second 100.
            .env("GIT_COMMITTER_DATE", "1970-01-01T00:01:00Z")
            .args(args)
            .output()?;
        anyhow::ensure!(status.status.success(), "fixture git setup failed");
        Ok(())
    };
    git(&["init", "-q", "-b", "main"])?;
    fs::create_dir(main.join(".gobby"))?;
    fs::write(
        main.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    fs::write(main.join("owned.rs"), "mod untouched;\nfn initial() {}\n")?;
    fs::write(main.join("untouched.rs"), "fn untouched(  ){}\n")?;
    git(&["add", ".gobby/project.json", "owned.rs", "untouched.rs"])?;
    git(&[
        "-c",
        "user.name=fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "-qm",
        "initial",
    ])?;
    let root = fixture.root()?;
    git(&["worktree", "add", "-q", "-b", "topic", root])?;
    let client = fixture.pool.get().await?;
    let rule = json!({"event": "before_tool", "when": "foreign_dirty_edit_conflict",
        "effects": [{"type": "block", "reason": "{{ foreign_dirty_edit_conflict }}"}]});
    client.execute(
        "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
         VALUES (gen_random_uuid(), 'fixture-edit-ownership', 100, $1, true, '[\"default\"]'::jsonb, $2)",
        &[&rule, &PROJECT],
    ).await?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &main.to_str().context("main checkout")?],
        )
        .await?;
    client
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, task_id, status)
             VALUES (gen_random_uuid(), $1, $2, 'topic', $3, $4, 'active')",
            &[&PROJECT, &MACHINE, &root, &TASK],
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET workspace_path = $2, source = $3 WHERE id = $1",
            &[&OWNER, &root, &source.as_str()],
        )
        .await?;
    drop(client);
    Ok(())
}

#[tokio::test]
async fn cherry_pick_recovery_honors_common_excludes() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let main_dir = tempfile::tempdir()?;
    let main = main_dir.path().canonicalize()?;
    register_linked_checkout(&fixture, SessionSource::Claude, &main).await?;
    fixture.seed(OWNER, &bound_call(fixture.root()?)).await?;
    fs::create_dir_all(main.join(".git/info"))?;
    fs::write(main.join(".git/info/exclude"), b"/target\n")?;
    std::os::unix::fs::symlink(&main, Path::new(fixture.root()?).join("target"))?;

    let lanes = lanes(&fixture, None);
    let mut failures = Vec::new();
    for (state, expected) in [
        ("ignored-only", HookDecision::Allow),
        ("with-unowned", HookDecision::Block),
    ] {
        if expected == HookDecision::Block {
            fixture.write("unowned.txt", "unattributed edit")?;
        }
        for flag in ["--continue", "--quit"] {
            let command = format!("git cherry-pick {flag}");
            let mut shell = event(&fixture, SessionSource::Claude, bash(&command))?;
            shell.event_type = HookEventType::BeforeTool;
            lanes
                .tool_attribution(LOCAL)
                .services
                .normalize(EpochScope::Local, &mut shell)
                .await
                .map_err(|_| anyhow::anyhow!("normalization failed for {command}"))?;
            let response =
                evaluate_before_tool(&fixture, shell, &format!("{state}-{flag}")).await?;
            let reason = response.reason.as_deref().unwrap_or_default();
            if response.decision != expected
                || (expected == HookDecision::Block
                    && (!reason.contains("- unowned.txt ") || reason.contains("- target ")))
            {
                failures.push(format!(
                    "{state} {command}: {:?} {reason}",
                    response.decision
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

async fn formatter_case(case: &str, suffix: &str) -> anyhow::Result<Vec<String>> {
    const ADD_FILE_CALL: &str = "fixture-add-file";
    let chained_codex = case == "codex-chained-formatter";
    let direct_codex = chained_codex || case == "codex-rustfmt";
    let source = if direct_codex {
        SessionSource::Codex
    } else {
        SessionSource::Claude
    };
    let (owned_path, before, after) = if direct_codex {
        ("nested/owned.rs", "fn edited(  ){}\n", "fn edited() {}\n")
    } else {
        (
            "owned.rs",
            "mod untouched;\nfn edited(  ){}\n",
            "mod untouched;\nfn edited() {}\n",
        )
    };
    let fixture = Fixture::new().await?;
    let main_dir = tempfile::tempdir()?;
    let main = main_dir.path().canonicalize()?;
    register_linked_checkout(&fixture, source, &main).await?;
    let root = fixture.root()?;
    let mut bound = bound_call(root);
    if direct_codex {
        let bindings = bound["task_tool_bindings"]
            .as_object_mut()
            .context("tool bindings")?;
        let call = bindings
            .remove(&format!("claude:{CALL}"))
            .context("fixture tool binding")?;
        if chained_codex {
            bindings.insert(format!("codex:{ADD_FILE_CALL}"), call.clone());
        }
        bindings.insert(format!("codex:{CALL}"), call);
        fs::create_dir(fixture.root.join("nested"))?;
    }
    fixture.seed(OWNER, &bound).await?;
    fixture.write("peer.rs", "peer edit")?;
    fixture.write("unknown.rs", "unattributed edit")?;
    fixture
        .seed(
            PEER,
            &json!({
                "claimed_tasks": {(PEER_TASK.to_string()): "#3"},
                "task_edited_checkout_hashes": {(PEER_TASK.to_string()): {(root): {
                    "peer.rs": blob("peer edit"),
                }}},
                "task_edited_checkout_times": {(PEER_TASK.to_string()): {(root): {
                    "peer.rs": 100.0,
                }}},
            }),
        )
        .await?;
    let lanes = lanes(&fixture, None);
    let receipts = receipts(&lanes, LOCAL);
    let edits = HookEditOwner::new(Arc::clone(&fixture.pool), || UnboundCheckoutBackend, None);
    let scope = HookEditScope {
        session: OWNER,
        project: PROJECT,
        machine: MACHINE,
        epoch: EpochScope::Local,
        deadline: std::time::Instant::now() + Duration::from_secs(30),
    };
    let edit_input = if chained_codex {
        let path = fixture.root.join(owned_path);
        let path = path.to_str().context("absolute patch path")?;
        json!({
            "tool_name": "apply_patch",
            "tool_input": format!("*** Begin Patch\n*** Add File: {path}\n+{before}*** End Patch"),
        })
    } else {
        json!({
            "tool_name": "Edit", "canonical_structured_mutation": true,
            "canonical_edit_file_paths": [owned_path],
            "tool_input": {"file_path": owned_path}
        })
    };
    let mut edit = event(&fixture, source, edit_input)?;
    let mut failures = Vec::new();
    fixture.write(owned_path, before)?;
    if chained_codex {
        edit.data
            .insert("verification_execution_id".into(), json!(ADD_FILE_CALL));
        lanes
            .tool_attribution(LOCAL)
            .services
            .normalize(EpochScope::Local, &mut edit)
            .await
            .map_err(|_| anyhow::anyhow!("Add File normalization failed"))?;
    }
    edits.record_file_mutation(scope, &edit, true).await?;
    assert!(
        fixture
            .claimed()
            .await?
            .get(owned_path)
            .is_some_and(|entry| entry.digest.as_ref() == Some(&blob(before))),
        "{case} initial file mutation did not receive edit credit"
    );
    let shell_input = if chained_codex {
        let reads = "sed -n '1,2p' owned.rs; gcode symbol-at owned.rs:1; rg -n untouched . | head";
        let mut read = event(
            &fixture,
            source,
            json!({"tool_name": "exec_command", "tool_input": {"cmd": reads, "workdir": root}}),
        )?;
        read.event_type = HookEventType::BeforeTool;
        lanes
            .tool_attribution(LOCAL)
            .services
            .normalize(EpochScope::Local, &mut read)
            .await
            .map_err(|_| anyhow::anyhow!("read-only prefix normalization failed"))?;
        assert_eq!(
            read.data["canonical_read_only"], true,
            "formatter prefix must be proven read-only"
        );
        json!({
            "tool_name": "exec_command",
            "tool_input": {"cmd": format!("{reads}; cargo fmt -p probe"), "workdir": root},
        })
    } else if direct_codex {
        json!({
            "tool_name": "exec_command",
            "tool_input": {"cmd": format!("rustfmt {owned_path}"), "workdir": root},
        })
    } else {
        let command = if case == "formatter" {
            "cargo fmt -p probe".to_owned()
        } else {
            format!("cd {root} && cargo fmt -p probe{suffix}")
        };
        bash(&command)
    };
    let mut shell = event(&fixture, source, shell_input)?;
    if case != "formatter" {
        shell.cwd = Some(main.to_str().context("main checkout")?.to_owned());
        shell.data.insert("cwd".into(), json!(shell.cwd));
    }
    shell.event_type = HookEventType::BeforeTool;
    lanes
        .tool_attribution(LOCAL)
        .services
        .normalize(EpochScope::Local, &mut shell)
        .await
        .map_err(|_| anyhow::anyhow!("normalization failed for {case}"))?;
    if chained_codex {
        assert_eq!(
            shell.data["canonical_formatter_mutation"], true,
            "the chain must retain the formatter marker"
        );
        assert_ne!(
            shell.data.get("canonical_mixed_formatter_mutation"),
            Some(&json!(true)),
            "read-only neighbors must preserve formatter-only attribution"
        );
    }
    if case == "unbound" {
        let mut state = fixture.variables(OWNER).await?;
        state["task_tool_bindings"] = Value::Null;
        fixture.seed(OWNER, &state).await?;
    }
    let (started, mut lines) = logged(receipts.begin(&shell, &OWNER)).await;
    started?;
    let mut begun = fixture.variables(OWNER).await?;
    let registered = begun["worktree_shell_calls"][CALL]["root"] == root;
    let should_register = !matches!(case, "unbound" | "ambiguous");
    if registered != should_register {
        failures.push(format!("{case} formatter checkout registered={registered}"));
    }
    if should_register
        && begun["worktree_shell_calls"][CALL]["formatter"]["owned"]
            != json!({(owned_path): blob(before)})
    {
        failures.push(format!("{case} did not capture just the owned preimage"));
    }
    match case {
        "stale" => {
            begun["task_tool_bindings"][format!("claude:{CALL}")]["checkout_tasks"][root] =
                json!(OTHER_TASK);
            fixture.seed(OWNER, &begun).await?;
        }
        "overlap" => {
            let mut peer = fixture.variables(PEER).await?;
            peer["worktree_shell_calls"]["peer-call"] = json!({
                "root": root, "started_at": begun["worktree_shell_calls"][CALL]["started_at"]
            });
            fixture.seed(PEER, &peer).await?;
        }
        "held" => {
            let mut peer = fixture.variables(PEER).await?;
            peer["session_dirty_files"] = json!([owned_path]);
            peer["session_dirty_file_checkouts"] = json!({(root): [owned_path]});
            fixture.seed(PEER, &peer).await?;
        }
        "failed" => {
            shell.metadata.insert("is_failure".into(), json!(true));
        }
        _ => {}
    }
    fixture.write("new.rs", "new during call")?;
    // Supply the formatter's output after taking the receipt snapshot.
    fixture.write(owned_path, after)?;
    fixture.write("untouched.rs", "fn untouched() {}\n")?;
    shell.event_type = HookEventType::AfterTool;
    let (recorded, more) =
        logged(receipts.record_worktree_shell_writes(&shell, &OWNER, None)).await;
    recorded?;
    lines.extend(more);
    lines.retain(|line| line.contains("Formatter call keeps no edit credit"));
    let reason = match case {
        "unbound" => Some("no claimed task was bound"),
        "ambiguous" => Some("its folder was not proven"),
        "stale" => Some("no owned file was proven"),
        "overlap" => Some("another call overlapped"),
        "held" => Some("another live session holds the files"),
        "failed" => Some("the formatter failed"),
        _ => None,
    };
    if lines.len() != usize::from(reason.is_some())
        || reason.is_some_and(|reason| !lines[0].contains(reason))
        || lines
            .iter()
            .any(|line| line.contains(root) || line.contains(owned_path) || line.contains("fmt"))
    {
        failures.push(format!("{case} logged {lines:?}, expected {reason:?}"));
    }
    receipts.adopt_shell_writes(&shell, &OWNER, None).await?;
    let settled = fixture.variables(OWNER).await?;
    if !settled["worktree_shell_calls"][CALL].is_null()
        || !settled["claimed_shell_snapshots"][CALL].is_null()
    {
        failures.push(format!("{case} receipt did not settle"));
    }
    let claimed = fixture.claimed().await?;
    let expected = blob(after);
    let keep = chained_codex
        || matches!(
            case,
            "formatter" | "codex-rustfmt" | "cd" | "status" | "redirect" | "pipe"
        );
    if claimed
        .get(owned_path)
        .is_some_and(|entry| entry.digest.as_ref() == Some(&expected))
        != keep
    {
        failures.push(format!(
            "{case} wrong ownership of {owned_path} (registered={registered})"
        ));
    }
    for (path, expected) in [
        (
            owned_path,
            if keep {
                HookDecision::Allow
            } else {
                HookDecision::Block
            },
        ),
        ("untouched.rs", HookDecision::Block),
        ("new.rs", HookDecision::Block),
        ("peer.rs", HookDecision::Block),
        ("unknown.rs", HookDecision::Block),
    ] {
        if path != owned_path && claimed.contains_key(path) {
            failures.push(format!("{case} unexpected claim of {path}"));
        }
        let response = next_edit(&fixture, source, path).await?;
        if response.decision != expected
            || (expected == HookDecision::Block
                && !response
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains(path)))
        {
            failures.push(format!(
                "{case} Edit {path}: {:?} {:?}",
                response.decision, response.reason
            ));
        }
    }
    Ok(failures)
}

#[tokio::test]
async fn codex_chained_formatter_keeps_native_add_file_credit() -> anyhow::Result<()> {
    let failures = formatter_case("codex-chained-formatter", "").await?;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn formatter_keeps_ownership_of_a_structured_edit_across_checkouts() -> anyhow::Result<()> {
    // The warnings say why an edit lost its task.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    let mut failures = Vec::new();
    for (case, suffix) in [
        ("formatter", ""),
        ("codex-rustfmt", ""),
        ("cd", ""),
        ("status", " && git status --short"),
        ("unbound", ""),
        ("ambiguous", " && cd /tmp"),
        ("stale", ""),
        ("overlap", ""),
        ("held", ""),
        ("failed", ""),
        ("redirect", " && git status --short > /dev/null 2>&1"),
        (
            "pipe",
            " && git status --short > /dev/null 2>&1; echo ok; grep warning /dev/null | head",
        ),
    ] {
        failures.extend(formatter_case(case, suffix).await?);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
