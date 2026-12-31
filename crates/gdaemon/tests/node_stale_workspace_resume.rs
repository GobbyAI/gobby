use std::{cell::Cell, fs, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, ensure};
use gobby_core::{
    checkout_admission::removal::{BranchDeletion, prepare_missing_worktree},
    git_checkout::clean_git,
};
use gobby_daemon::{
    node_commands::{CONTRACT_VERSION, WorkspaceMode},
    nodes::agents::{
        NodeAgents, commands::dispatch, launch::LaunchContext, sandbox::runtime::SrtInstallation,
        state::WorkspaceRecord,
    },
};
use serde_json::{Value, json};
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    source: PathBuf,
    selected: PathBuf,
    unrelated: PathBuf,
    project: Uuid,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("node");
        let source = root.join("source");
        let project = Uuid::new_v4();
        let managed = home.join("worktrees").join(project.to_string());
        fs::create_dir_all(&managed)?;
        fs::create_dir(&source)?;
        let case = Self {
            _temp: temp,
            home,
            source,
            selected: managed.join("selected"),
            unrelated: managed.join("unrelated"),
            project,
        };
        case.git(&["init", "-b", "main"])?;
        case.git(&["commit", "--allow-empty", "-m", "base"])?;
        for (name, path) in [("topic", &case.selected), ("unrelated", &case.unrelated)] {
            case.git(&[
                "worktree",
                "add",
                "-b",
                name,
                path.to_str().context("fixture path")?,
            ])?;
            fs::remove_dir_all(path)?;
        }
        Ok(case)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let output = clean_git()
            .into_std()
            .current_dir(&self.source)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()?;
        ensure!(output.status.success(), "fixture Git operation failed");
        Ok(String::from_utf8(output.stdout)?)
    }

    async fn persist(&self, policy: BranchDeletion<'_>) -> Result<WorkspaceRecord> {
        let plan = prepare_missing_worktree(&self.selected, &self.source, "topic", policy)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .context("pending removal proof")?;
        let record = WorkspaceRecord {
            mode: WorkspaceMode::Worktree,
            path: self.selected.clone(),
            branch_name: "topic".into(),
            base_branch: Some("main".into()),
            source_root: self.source.clone(),
            reused: false,
            created: false,
            removal_witness: Some(plan.witness),
            stale_removal: Some(plan.intent),
        };
        let agents = NodeAgents::open(&self.home)?;
        let mut state = agents.state.lock().await;
        state.removals.insert("pending".into(), record.clone());
        state.commit(&agents.home, &agents.changed)?;
        Ok(record)
    }

    async fn dispatch_after_restart(&self) -> Result<(Arc<NodeAgents>, Value)> {
        let agents = Arc::new(NodeAgents::open(&self.home)?);
        let context = Arc::new(LaunchContext {
            installation: SrtInstallation {
                root: PathBuf::new(),
                node: PathBuf::new(),
                runner: PathBuf::new(),
            },
            front_door_url: String::new(),
            home: self.home.clone(),
            path_env: String::new(),
            ambient: Default::default(),
            cache_env: Default::default(),
            daemon_port: 0,
            websocket_port: 0,
            platform: std::env::consts::OS.into(),
        });
        let request_id = Uuid::new_v4();
        let reply = dispatch(
            agents.clone(),
            context,
            json!({
                "type": "command",
                "v": CONTRACT_VERSION,
                "request_id": request_id,
                "command": "workspace.remove",
                "payload": {
                    "project_id": self.project,
                    "mode": "worktree",
                    "path": self.selected,
                    "source_root": self.source,
                    "branch_name": "topic",
                    "force": false,
                    "force_delete_branch": false,
                    "merged_into": "main",
                },
            }),
        )
        .await;
        assert_eq!(reply["request_id"], request_id.to_string());
        Ok((agents, reply))
    }

    fn assert_workspace(&self, selected: bool, branch: bool) -> Result<()> {
        let inventory = self.git(&["worktree", "list", "--porcelain", "-z"])?;
        let registered = |path: &std::path::Path| {
            let entry = format!("worktree {}", path.display());
            inventory.split('\0').any(|field| field == entry)
        };
        assert!(
            registered(&self.unrelated),
            "unrelated registration was removed"
        );
        assert_eq!(registered(&self.selected), selected);
        let refs = self.git(&["for-each-ref", "--format=%(refname)", "refs/heads/"])?;
        assert_eq!(refs.lines().any(|line| line == "refs/heads/topic"), branch);
        Ok(())
    }
}

#[tokio::test]
async fn missing_workspace_command_resumes_persisted_intent_at_either_boundary() -> Result<()> {
    for after_registration in [false, true] {
        let case = Fixture::new()?;
        let policy = if after_registration {
            BranchDeletion::MergedInto("main")
        } else {
            BranchDeletion::Keep
        };
        let record = case.persist(policy).await?;
        case.assert_workspace(true, true)?;
        if after_registration {
            let checks = Cell::new(0);
            let result = record.stale_removal.as_ref().context("intent")?.finish(
                record.removal_witness.as_ref().context("witness")?,
                &record.path,
                &record.source_root,
                || {
                    checks.set(checks.get() + 1);
                    checks.get() == 1
                },
            );
            assert!(result.is_err());
            case.assert_workspace(false, true)?;
        }

        let (node, reply) = case.dispatch_after_restart().await?;
        assert_eq!(reply["result"]["outcome"], "removed", "{reply}");
        assert!(node.state.lock().await.removals.is_empty());
        assert!(
            NodeAgents::open(&case.home)?
                .state
                .lock()
                .await
                .removals
                .is_empty()
        );
        case.assert_workspace(false, !after_registration)?;
    }
    Ok(())
}

#[tokio::test]
async fn missing_workspace_retry_preserves_a_replacement_registration() -> Result<()> {
    let case = Fixture::new()?;
    case.persist(BranchDeletion::MergedInto("main")).await?;
    let selected = case.selected.to_str().context("fixture path")?;
    case.git(&["worktree", "remove", selected])?;
    case.git(&["worktree", "add", "-b", "replacement", selected])?;
    fs::remove_dir_all(&case.selected)?;

    let (node, reply) = case.dispatch_after_restart().await?;
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(node.state.lock().await.removals.contains_key("pending"));
    case.assert_workspace(true, true)
}
