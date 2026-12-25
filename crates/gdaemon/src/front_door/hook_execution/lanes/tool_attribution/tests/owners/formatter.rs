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
            .args(args)
            .output()?;
        anyhow::ensure!(status.status.success(), "fixture git setup failed");
        Ok(())
    };
    git(&["init", "-q", "-b", "main"])?;
    fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n[lib]\npath = \"owned.rs\"\n",
    )?;
    fs::write(main.join("owned.rs"), "fn initial() {}\n")?;
    git(&["add", "Cargo.toml", "owned.rs"])?;
    git(&[
        "-c", "user.name=fixture", "-c", "user.email=fixture@example.test",
        "commit", "-qm", "initial",
    ])?;
    let root = fixture.root()?;
    git(&["worktree", "add", "-q", "--detach", root])?;
    fixture.pool.get().await?.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3), ($1, $2, $4)",
        &[&MACHINE, &PROJECT, &root, &main.to_str().context("main checkout")?],
    ).await?;
    fixture.seed(OWNER, &bound_call(root)).await?;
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
    let edit = event(&fixture, SessionSource::Claude, json!({
        "tool_name": "Edit", "canonical_structured_mutation": true,
        "canonical_edit_file_paths": ["owned.rs"],
        "tool_input": {"file_path": "owned.rs"}
    }))?;
    let mut lost = Vec::new();
    for (case, suffix) in [
        ("formatter", ""),
        ("cd", ""),
        ("status", " && git status --short"),
        ("redirect", " && git status --short && cargo clippy > check.log 2>&1"),
        ("pipe", " && git status --short && cargo clippy > check.log 2>&1; echo ok; grep warning check.log | head"),
    ] {
        fixture.write("owned.rs", "fn edited(  ){}\n")?;
        edits.record_file_mutation(scope, &edit, true).await?;
        assert!(fixture.claimed().await?.contains_key("owned.rs"), "{case} edit");
        let command = if case == "formatter" {
            "cargo fmt".to_owned()
        } else {
            format!("cd {root} && cargo fmt{suffix}")
        };
        let mut shell = event(&fixture, SessionSource::Claude, bash(&command))?;
        if case != "formatter" {
            shell.cwd = Some(main.to_str().context("main checkout")?.to_owned());
            shell.data.insert("cwd".into(), json!(shell.cwd));
        }
        shell.event_type = HookEventType::BeforeTool;
        lanes.tool_attribution(LOCAL).services.normalize(EpochScope::Local, &mut shell).await
            .map_err(|_| anyhow::anyhow!("normalization failed for {case}"))?;
        receipts.begin(&shell, &OWNER).await?;
        let begun = fixture.variables(OWNER).await?;
        let registered = begun["worktree_shell_calls"][CALL]["root"] == root;
        let status = Command::new("cargo").current_dir(root).arg("fmt").output()?;
        anyhow::ensure!(status.status.success(), "fixture formatter failed");
        assert_eq!(fs::read_to_string(fixture.root.join("owned.rs"))?, "fn edited() {}\n");
        shell.event_type = HookEventType::AfterTool;
        receipts.record_worktree_shell_writes(&shell, &OWNER, None).await?;
        if !fixture.claimed().await?.contains_key("owned.rs") {
            lost.push((case, registered));
        }
    }
    assert!(lost.is_empty(), "lost ownership (case, registered): {lost:?}");
    Ok(())
}
