use super::*;
use crate::front_door::hook_execution::UnboundCheckoutBackend;
use crate::hook_edit_owners::{HookEditOwner, HookEditScope};

#[tokio::test]
async fn formatter_keeps_ownership_of_a_structured_edit_across_checkouts() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let main_dir = tempfile::tempdir()?;
    let main = main_dir.path().canonicalize()?;
    let git = |args: &[&str]| -> anyhow::Result<()> {
        let status = Command::new("git")
            .current_dir(&main)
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
    fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n[lib]\npath = \"owned.rs\"\n",
    )?;
    fs::write(main.join("owned.rs"), "mod untouched;\nfn initial() {}\n")?;
    fs::write(main.join("untouched.rs"), "fn untouched(  ){}\n")?;
    git(&[
        "add",
        ".gobby/project.json",
        "Cargo.toml",
        "owned.rs",
        "untouched.rs",
    ])?;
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
        .execute("UPDATE sessions SET workspace_path = $2 WHERE id = $1", &[&OWNER, &root])
        .await?;
    drop(client);
    fixture.seed(OWNER, &bound_call(root)).await?;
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
    let edit = event(
        &fixture,
        SessionSource::Claude,
        json!({
            "tool_name": "Edit", "canonical_structured_mutation": true,
            "canonical_edit_file_paths": ["owned.rs"],
            "tool_input": {"file_path": "owned.rs"}
        }),
    )?;
    let mut lost = Vec::new();
    let mut granted = Vec::new();
    for (case, suffix) in [
        ("formatter", ""),
        ("cd", ""),
        ("status", " && git status --short"),
        ("redirect", " && git status --short && cargo clippy > check.log 2>&1"),
        ("pipe", " && git status --short && cargo clippy > check.log 2>&1; echo ok; grep warning check.log | head"),
    ] {
        fixture.write("owned.rs", "mod untouched;\nfn edited(  ){}\n")?;
        fixture.write("untouched.rs", "fn untouched(  ){}\n")?;
        edits.record_file_mutation(scope, &edit, true).await?;
        assert!(fixture.claimed().await?.contains_key("owned.rs"), "{case} edit");
        let command = if case == "formatter" {
            "cargo fmt -p probe".to_owned()
        } else {
            format!("cd {root} && cargo fmt -p probe{suffix}")
        };
        let mut shell = event(&fixture, SessionSource::Claude, bash(&command))?;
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
        receipts.begin(&shell, &OWNER).await?;
        let begun = fixture.variables(OWNER).await?;
        let registered = begun["worktree_shell_calls"][CALL]["root"] == root;
        let status = Command::new("cargo")
            .current_dir(root)
            .args(["fmt", "-p", "probe"])
            .output()?;
        anyhow::ensure!(status.status.success(), "fixture formatter failed");
        assert_eq!(
            fs::read_to_string(fixture.root.join("owned.rs"))?,
            "mod untouched;\nfn edited() {}\n"
        );
        assert_eq!(
            fs::read_to_string(fixture.root.join("untouched.rs"))?,
            "fn untouched() {}\n"
        );
        shell.event_type = HookEventType::AfterTool;
        receipts.record_worktree_shell_writes(&shell, &OWNER, None).await?;
        let claimed = fixture.claimed().await?;
        if !claimed.contains_key("owned.rs") {
            lost.push((case, registered));
        }
        for path in ["peer.rs", "unknown.rs", "untouched.rs"] {
            if claimed.contains_key(path) {
                granted.push((case, path));
            }
        }
    }
    assert!(
        lost.is_empty() && granted.is_empty(),
        "lost ownership (case, registered): {lost:?}, unexpected grants: {granted:?}"
    );
    Ok(())
}
