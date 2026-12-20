//! B2 rows for the graceful settle: calls whose recorded jobs are gone when their session ends.

use super::*;

/// The recorded job tree of a reaped child, which is provably empty.
fn gone_tree() -> anyhow::Result<Value> {
    let mut gone = std::process::Command::new("/usr/bin/true").spawn()?;
    let pid = gone.id();
    gone.wait()?;
    Ok(json!({"groups": {pid.to_string(): 1.0}, "sessions": {}}))
}

fn shell_call(root: &Path, tree: &Value) -> Value {
    json!({
        "root": root, "started_at": 1.0, "attributable": true, "overlapped": false,
        "dirty": {}, "output_path": "/end-lane/output", "job_tree": tree,
    })
}

fn git_call(call_id: &str, tree: &Value) -> Value {
    json!({
        "call_id": call_id, "pending": true, "started_at": 1.0, "before": null,
        "before_hashes": {}, "continuing": false, "previous": {"call_id": "earlier"},
        "output_path": "/end-lane/output", "job_tree": tree,
    })
}

/// Binds the session to this process's parent, so its owner is proved live.
async fn seed_owner(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "UPDATE sessions SET terminal_context = '{{\"parent_pid\": {}}}'::jsonb
             WHERE id = '{SESSION}'",
            std::os::unix::process::parent_id()
        ))
        .await
}

fn receipts(fixture: &Fixture) -> ShellReceiptOwner<NoLedger> {
    ShellReceiptOwner::new(Arc::clone(&fixture.pool), NoLedger, scope(), uuid(HUB))
}

/// A repository in the middle of a merge, whose own configuration names a program that Git
/// runs when it inspects the changed file. Returns the file that program leaves.
fn merging_repo(root: &Path) -> anyhow::Result<std::path::PathBuf> {
    tagged_repo(root)?;
    let ran = root.with_extension("ran");
    std::fs::write(root.join("probe.txt"), "before\n")?;
    std::fs::write(root.join(".gitattributes"), "probe.txt filter=probe\n")?;
    let clean = format!("touch '{}'; cat", ran.display());
    for args in [&["add", "."][..], &["config", "filter.probe.clean", &clean]] {
        let output = std::process::Command::new("/usr/bin/git")
            .args(args)
            .current_dir(root)
            .env_clear()
            .envs([
                ("PATH", "/usr/bin:/bin"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ])
            .output()?;
        anyhow::ensure!(output.status.success(), "fixture git {args:?} failed");
    }
    std::fs::write(root.join("probe.txt"), "after the index\n")?;
    let head = std::fs::read(root.join(".git/refs/heads/trunk"))?;
    std::fs::write(root.join(".git/MERGE_HEAD"), head)?;
    anyhow::ensure!(!ran.exists(), "the fixture itself must not run the filter");
    Ok(ran)
}

/// Security G1. The registered checkout is the control: there Git does run the repository's
/// program, and the operation in progress keeps its completed entry.
#[test]
fn a_stopped_git_call_runs_no_git_in_an_unregistered_folder() -> anyhow::Result<()> {
    run(async |fixture| {
        let known = fixture.homes.user_home.join("known");
        let unknown = fixture.homes.user_home.join("unknown");
        let known_ran = merging_repo(&known)?;
        let unknown_ran = merging_repo(&unknown)?;
        register_checkout(&fixture, &known).await?;
        let (known, unknown) = (known.canonicalize()?, unknown.canonicalize()?);
        let key = |root: &Path| root.to_str().map(str::to_owned).context("a UTF-8 checkout");
        let tree = gone_tree()?;
        fixture
            .seed_variables(json!({"git_operation_ownership": {
                key(&known)?: git_call("gone", &tree),
                key(&unknown)?: git_call("gone", &tree),
            }}))
            .await?;
        seed_owner(&fixture).await?;
        let receipts = receipts(&fixture);
        fixture
            .end_with(Ended::new("logout"), Some(&receipts))
            .await?;
        let entries = &fixture.variables().await?["git_operation_ownership"];
        assert!(
            entries.get(key(&unknown)?).is_none(),
            "the entry is removed, and the earlier one is not restored: {entries}"
        );
        assert!(
            !unknown_ran.exists(),
            "no Git ran in the unregistered folder"
        );
        let finished = &entries[key(&known)?];
        assert!(finished["identity"].is_string(), "the merge is still open");
        assert_eq!(finished.get("pending"), None);
        assert!(
            known_ran.exists(),
            "the control proves the program is reachable"
        );
        Ok(())
    })
}

/// It would otherwise stay in flight for every other session, with no time limit.
#[test]
fn a_stopped_shell_call_settles_in_an_unregistered_checkout() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("unregistered");
        tagged_repo(&root)?;
        std::fs::write(root.join("edited.txt"), "edit\n")?;
        fixture
            .seed_variables(json!({"worktree_shell_calls": {
                "gone": shell_call(&root.canonicalize()?, &gone_tree()?),
            }}))
            .await?;
        seed_owner(&fixture).await?;
        let receipts = receipts(&fixture);
        fixture
            .end_with(Ended::new("logout"), Some(&receipts))
            .await?;
        let variables = fixture.variables().await?;
        assert!(variables["worktree_shell_calls"].get("gone").is_none());
        assert!(
            !variables.to_string().contains("edited.txt"),
            "nothing in an unregistered checkout is credited"
        );
        Ok(())
    })
}

#[test]
fn settling_the_same_owner_twice_changes_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        tagged_repo(&root)?;
        register_checkout(&fixture, &root).await?;
        fixture
            .seed_variables(json!({"worktree_shell_calls": {
                "gone": shell_call(&root.canonicalize()?, &gone_tree()?),
            }}))
            .await?;
        seed_owner(&fixture).await?;
        let receipts = receipts(&fixture);
        let first = receipts.settle_graceful_owner(&uuid(SESSION)).await?;
        assert_eq!(first, BTreeSet::from(["gone".to_owned()]));
        let settled = fixture.variables().await?;
        assert!(settled["worktree_shell_calls"].get("gone").is_none());
        assert!(
            receipts
                .settle_graceful_owner(&uuid(SESSION))
                .await?
                .is_empty()
        );
        assert_eq!(fixture.variables().await?, settled);
        Ok(())
    })
}

/// Registers `root` as an active worktree of the fixture project.
async fn register_worktree(fixture: &Fixture, root: &Path) -> anyhow::Result<()> {
    let root = root.canonicalize()?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, status)
             VALUES (gen_random_uuid(), $1, $2, $3, 'active')",
            &[
                &uuid(PROJECT),
                &uuid(HUB),
                &root.to_str().context("a UTF-8 worktree")?,
            ],
        )
        .await?;
    Ok(())
}

/// Refuses the credit for one checkout.
struct RefusingLedger(std::path::PathBuf);

impl ShellWriteLedger for RefusingLedger {
    async fn claimed_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        Ok(BTreeMap::new())
    }

    async fn held_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
        _: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    async fn record(&self, _: &Transaction<'_>, edits: ShellEdits<'_>) -> anyhow::Result<()> {
        anyhow::ensure!(edits.checkout.root != self.0, "end lane fixture");
        Ok(())
    }
}

/// The refused call is the first one settled, and its write rolls back, so it still waits.
#[test]
fn one_call_that_cannot_settle_does_not_stop_the_others() -> anyhow::Result<()> {
    run(async |fixture| {
        let tree = gone_tree()?;
        let mut calls = serde_json::Map::new();
        let mut roots = Vec::new();
        for name in ["a-refused", "b-settled"] {
            let root = fixture.homes.user_home.join(name);
            tagged_repo(&root)?;
            // A machine holds one checkout per project, so the second root is a worktree.
            if name == "a-refused" {
                register_checkout(&fixture, &root).await?;
            } else {
                register_worktree(&fixture, &root).await?;
            }
            std::fs::write(root.join("edited.txt"), "edit\n")?;
            let root = root.canonicalize()?;
            calls.insert(name.into(), shell_call(&root, &tree));
            roots.push(root);
        }
        fixture
            .seed_variables(json!({"worktree_shell_calls": calls}))
            .await?;
        seed_owner(&fixture).await?;
        let ledger = RefusingLedger(roots.remove(0));
        let receipts =
            ShellReceiptOwner::new(Arc::clone(&fixture.pool), ledger, scope(), uuid(HUB));
        let settled = receipts.settle_graceful_owner(&uuid(SESSION)).await;
        assert!(settled.is_err(), "the failure is reported");
        let calls = &fixture.variables().await?["worktree_shell_calls"];
        assert!(
            calls.get("a-refused").is_some(),
            "the refused write rolled back"
        );
        assert!(
            calls.get("b-settled").is_none(),
            "the other call still settles"
        );
        Ok(())
    })
}

/// A guard: it passes before the settle step and must still pass after it. Only the end of the
/// session proves that a background call is over; the call's own tool result does not.
#[test]
fn a_tool_result_leaves_a_background_call_waiting() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        tagged_repo(&root)?;
        register_checkout(&fixture, &root).await?;
        let root = root.canonicalize()?;
        let background = shell_call(&root, &gone_tree()?);
        let mut foreground = background.clone();
        foreground["output_path"] = Value::Null;
        let mut unproven = foreground.clone();
        unproven["pending_receipt"] = json!(true);
        fixture
            .seed_variables(json!({"worktree_shell_calls": {
                "background": background, "foreground": foreground, "unproven": unproven,
            }}))
            .await?;
        let before = fixture.variables().await?;
        let receipts = receipts(&fixture);
        for call in ["background", "unproven", "foreground"] {
            let event = HookEvent {
                event_type: HookEventType::AfterTool,
                session_id: "end-lane-live".into(),
                source: SessionSource::Claude,
                timestamp: OffsetDateTime::now_utc(),
                data: serde_json::Map::from_iter([(
                    "verification_execution_id".into(),
                    json!(call),
                )]),
                machine_id: Some(HUB.into()),
                cwd: None,
                user_id: None,
                project_id: Some(PROJECT.into()),
                task_id: None,
                workflow_id: None,
                metadata: Default::default(),
                lifecycle: Default::default(),
            };
            receipts
                .record_worktree_shell_writes(&event, &uuid(SESSION), None)
                .await?;
        }
        let after = fixture.variables().await?;
        for call in ["background", "unproven"] {
            assert_eq!(
                after["worktree_shell_calls"][call], before["worktree_shell_calls"][call],
                "{call}"
            );
        }
        assert!(
            after["worktree_shell_calls"].get("foreground").is_none(),
            "the control: an ordinary call settles on its own result"
        );
        Ok(())
    })
}
