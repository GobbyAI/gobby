//! Execute recorded merge invocations through the production registry and native gateway.

use super::*;
use crate::ag4_checkouts_sync::git;
use anyhow::Result;
use gobby_core::admission::Caller;
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::mcp::authority::DaemonOwnedAuthority;
use gobby_daemon::mcp::cancel::{CallEntry, InProcessCall, Registry, Upstream};
use std::fs;
use tempfile::TempDir;
use uuid::Uuid;

const SERVER: &str = "gobby-merge";
const USER: &str = "d1000000-4000-4f00-8a01-000000000001";
const MACHINE: &str = "d1000000-4000-4f00-8a01-000000000002";
const SESSION: &str = "d1000000-4000-4f00-8a01-000000000003";
const PROJECT: &str = "a8138497-8b77-59fd-8b1a-bddf5933d222";
const WORKTREE: &str = "d1000254-4000-4f00-8a01-000000000001";

struct NativeOnly;

impl Upstream for NativeOnly {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        panic!("unexpected upstream dispatch")
    }
}

struct Gateway {
    entry: CallEntry,
    root: PathBuf,
    _home: TempDir,
    _database: gobby_test_support::database::RunDatabase,
}

impl Gateway {
    fn open() -> Result<Self> {
        let database = crate::fixture_database::ready_database().expect("isolated test hub");
        let home = tempfile::tempdir()?;
        let path = home.path().canonicalize()?;
        fs::write(path.join("machine_id"), MACHINE)?;
        let root = path.join("checkout");
        fs::create_dir(&root)?;
        git(&root, &["init", "-b", "trunk"])?;
        git(&root, &["config", "user.name", "Merge fixture"])?;
        git(&root, &["config", "user.email", "merge@example.test"])?;
        git(&root, &["config", "commit.gpgsign", "false"])?;
        fs::write(root.join("README.md"), "base\n")?;
        git(&root, &["add", "README.md"])?;
        git(&root, &["commit", "-m", "base"])?;
        git(&root, &["branch", "synthetic-side"])?;
        fs::write(root.join("README.md"), "trunk\n")?;
        git(&root, &["commit", "-am", "trunk"])?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.batch_execute(&format!(
            "INSERT INTO users (id,email,name,password_hash) VALUES ('{USER}','merge@example.test','Fixture','fixture');
             INSERT INTO machines (id,hostname,owner_user_id) VALUES ('{MACHINE}','merge-fixture','{USER}');
             INSERT INTO projects (id,name) VALUES ('{PROJECT}','merge-fixture');
             INSERT INTO sessions (id,external_id,machine_id,source,project_id,status)
               VALUES ('{SESSION}','merge-fixture','{MACHINE}','test','{PROJECT}','active');"
        ))?;
        db.execute(
            "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name,base_branch,status)
             VALUES ($1,$2,$3,$4,'trunk','synthetic-side','active')",
            &[&Uuid::parse_str(WORKTREE)?, &Uuid::parse_str(PROJECT)?, &Uuid::parse_str(MACHINE)?, &root.to_str().expect("fixture path")],
        )?;
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-merge-gateway".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let mut services = Extensions::new();
        services.insert(TemplatesHome(path));
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            pool,
            services: &mut services,
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
        })?;
        let keys = MERGE_TOOLS.map(|(tool, _)| ToolKey::new(SERVER, tool));
        let table = gobby_daemon::serve::backend_table(&registry, &keys, Some(Arc::new(AllowAll)))?;
        let tools = NativeTools::new(registry, table, Arc::new(NoSessions));
        let entry = CallEntry::new(
            Arc::new(tools),
            Arc::new(Registry::new()),
            Arc::new(NativeOnly),
        );
        Ok(Self {
            entry,
            root,
            _home: home,
            _database: database,
        })
    }

    async fn call(&self, tool: &str, args: &Value) -> Value {
        let authority = DaemonOwnedAuthority::from_caller(&Caller::DaemonOwned {
            pipeline_execution_id: Some("merge-fixture".into()),
            launcher: LauncherScope::bound(Some(USER.into())),
        })
        .expect("verified fixture launcher");
        self.entry
            .call_in_process(InProcessCall {
                authority,
                session_id: Some(SESSION),
                project_id: Some(PROJECT),
                call: CanonicalCall {
                    server: SERVER.into(),
                    tool: tool.into(),
                    arguments: args.as_object().expect("recorded arguments").clone(),
                },
            })
            .await
    }
}

macro_rules! recorded {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/catalog_src_mcp_",
            $name,
            ".json"
        )))?
    };
}

#[test]
fn recorded_merge_rows_reach_native_gateway_without_git_changes() -> Result<()> {
    let gateway = Gateway::open()?;
    let cases = [
        recorded!("merge_start_missing_worktree"),
        recorded!("merge_status_missing_resolution"),
        recorded!("merge_resolve_missing_conflict"),
        recorded!("merge_apply_missing_resolution"),
        recorded!("merge_abort_missing_resolution"),
        recorded!("probe_branch_protection_no_origin"),
        recorded!("analyze_merge_landscape_worktree_divergence"),
        recorded!("predict_conflicts_empty_worktree_ids"),
        recorded!("cherry_pick_into_worktree_empty_commits"),
        recorded!("merge_subset_empty_paths"),
        recorded!("verify_in_worktree_git_status"),
        recorded!("inspect_merge_state_unknown_worktree"),
    ];
    let head = git(&gateway.root, &["rev-parse", "HEAD"])?;
    let index = fs::read(gateway.root.join(".git/index"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for ((name, _), case) in MERGE_TOOLS.into_iter().zip(cases) {
        let invocation = &case["invocation"];
        assert_eq!(invocation["server"], SERVER);
        assert_eq!(invocation["tool"], name);
        let mut args = invocation["arguments"].clone();
        if matches!(name, "verify_in_worktree" | "probe_branch_protection") {
            args["worktree_id"] = json!(WORKTREE);
        }
        let reply = runtime.block_on(gateway.call(name, &args));
        let expected = &case["response"];
        if name == "analyze_merge_landscape" {
            assert_eq!(reply["worktrees"][0]["worktree_id"], WORKTREE, "{reply}");
            assert_eq!(reply["worktrees"][0]["branch"], "trunk");
        } else if expected["success"] == true {
            assert_eq!(reply, expected["result"], "{name}");
        } else {
            assert_eq!(reply, *expected, "{name}");
        }
        assert_eq!(git(&gateway.root, &["rev-parse", "HEAD"])?, head, "{name}");
        assert_eq!(fs::read(gateway.root.join(".git/index"))?, index, "{name}");
        assert!(!gateway.root.join(".git/MERGE_HEAD").exists(), "{name}");
    }
    Ok(())
}

#[test]
fn pending_metadata_recovery_is_a_gateway_tool_error() -> Result<()> {
    let gateway = Gateway::open()?;
    let metadata = gateway.root.join(".gobby");
    fs::create_dir(&metadata)?;
    fs::write(
        metadata.join("project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    let recovery = metadata.join(".project-update-recovery");
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(&recovery)?;
    fs::write(recovery.join("pending"), "pending")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let args = json!({"worktree_id": WORKTREE, "command": "git status --porcelain"});
    let reply = runtime.block_on(gateway.call("verify_in_worktree", &args));
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["tool_name"], "verify_in_worktree", "{reply}");
    assert_eq!(reply["error_code"], "pending_recovery", "{reply}");
    assert!(reply.get("exit_code").is_none());
    assert_eq!(fs::read_to_string(recovery.join("pending"))?, "pending");
    Ok(())
}

#[test]
fn gateway_checks_the_registered_session_before_starting_a_merge() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    git(
        root,
        &["switch", "-c", "synthetic-incoming", "synthetic-side"],
    )?;
    fs::write(root.join("README.md"), "incoming\n")?;
    git(root, &["commit", "-am", "incoming"])?;
    git(root, &["switch", "trunk"])?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    let other = Uuid::new_v4();
    db.execute(
        "INSERT INTO sessions (id,external_id,machine_id,source,project_id,status)
         VALUES ($1,'competing-session',$2,'test',$3,'active')",
        &[
            &other,
            &Uuid::parse_str(MACHINE)?,
            &Uuid::parse_str(PROJECT)?,
        ],
    )?;
    db.execute(
        "UPDATE worktrees SET agent_session_id=$1 WHERE id=$2",
        &[&other, &Uuid::parse_str(WORKTREE)?],
    )?;
    let case = recorded!("merge_start_conflicting_resolution");
    let mut args = case["invocation"]["arguments"].clone();
    args["worktree_id"] = json!(WORKTREE);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let refused = runtime.block_on(gateway.call("merge_start", &args));
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused["error_code"].is_string(), "{refused}");
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read_to_string(root.join("README.md"))?, "trunk\n");
    assert!(!root.join(".git/MERGE_HEAD").exists());
    assert_eq!(
        db.query_one("SELECT count(*) FROM merge_resolutions", &[])?
            .get::<_, i64>(0),
        0
    );
    db.execute(
        "UPDATE worktrees SET agent_session_id=$1 WHERE id=$2",
        &[&Uuid::parse_str(SESSION)?, &Uuid::parse_str(WORKTREE)?],
    )?;
    let started = runtime.block_on(gateway.call("merge_start", &args));
    let expected = &case["response"];
    assert_eq!(started["conflicts"], expected["conflicts"], "{started}");
    assert_eq!(started["needs_human_review"], true);
    assert!(root.join(".git/MERGE_HEAD").exists());
    let resolution = started["resolution_id"].as_str().expect("resolution");
    let status =
        runtime.block_on(gateway.call("merge_status", &json!({"resolution_id": resolution})));
    assert_eq!(status["pending_count"], 1, "{status}");
    assert!(status["resolution"].get("git_operation").is_none());
    let conflict = &status["conflicts"][0]["id"];
    let manual = recorded!("merge_resolve_manual_content_accepted");
    let mut resolve = manual["invocation"]["arguments"].clone();
    resolve["conflict_id"] = conflict.clone();
    let resolved = runtime.block_on(gateway.call("merge_resolve", &resolve));
    assert_eq!(resolved["resolution_method"], "manual", "{resolved}");
    let applied =
        runtime.block_on(gateway.call("merge_apply", &json!({"resolution_id": resolution})));
    assert!(applied.get("error").is_none(), "{applied}");
    assert_eq!(
        fs::read_to_string(root.join("README.md"))?,
        resolve["resolved_content"].as_str().unwrap()
    );
    assert!(!root.join(".git/MERGE_HEAD").exists());
    assert!(git(root, &["status", "--porcelain"])?.is_empty());
    git(
        root,
        &["merge-base", "--is-ancestor", "synthetic-incoming", "HEAD"],
    )?;
    Ok(())
}
