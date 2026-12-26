//! Execute recorded merge invocations through the production registry and native gateway.

use super::*;
use anyhow::{Context, Result};
use axum::http::{HeaderMap, HeaderValue, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::caller_sessions::HubCallerSessions;
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, Registry, Upstream};
use std::fs;
use tempfile::TempDir;
use uuid::Uuid;

const SERVER: &str = "gobby-merge";
const USER: &str = "d1000000-4000-4f00-8a01-000000000001";
const MACHINE: &str = "d1000000-4000-4f00-8a01-000000000002";
const SESSION: &str = "d1000000-4000-4f00-8a01-000000000003";
const PROJECT: &str = "a8138497-8b77-59fd-8b1a-bddf5933d222";
const WORKTREE: &str = "d1000254-4000-4f00-8a01-000000000001";

fn git(root: &std::path::Path, args: &[&str]) -> Result<String> {
    Ok(crate::ag4_checkouts_sync::git(root, args)?
        .trim_end_matches('\n')
        .into())
}

struct NativeOnly;

#[derive(Default)]
struct Model {
    answers: std::sync::Mutex<Vec<Option<String>>>,
    prompts: std::sync::Mutex<Vec<String>>,
    pause: std::sync::Mutex<Option<ModelPause>>,
}

#[derive(Default)]
struct ModelPause {
    entered: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

impl gobby_source::merge::MergeResolver for Model {
    fn resolve(&self, prompt: String) -> gobby_core::route_family::BoxFut<'_, Option<String>> {
        self.prompts.lock().unwrap().push(prompt);
        let pause = self.pause.lock().unwrap().take();
        Box::pin(async move {
            if let Some(pause) = pause {
                pause.entered.notify_one();
                pause.resume.notified().await;
            }
            self.answers.lock().unwrap().pop().flatten()
        })
    }
}

struct AdmissionPolicy {
    pool: Arc<Pool>,
    next_owner: std::sync::Mutex<Option<Uuid>>,
    next_epoch: std::sync::Mutex<Option<i64>>,
}

impl PreDispatch for AdmissionPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        let next_owner = self.next_owner.lock().unwrap().take();
        let next_epoch = self.next_epoch.lock().unwrap().take();
        Box::pin(async move {
            if let Some(owner) = next_owner {
                self.pool
                    .get()
                    .await
                    .unwrap()
                    .execute(
                        "UPDATE machines SET owner_user_id=$1 WHERE id=$2",
                        &[&owner, &Uuid::parse_str(MACHINE).unwrap()],
                    )
                    .await
                    .unwrap();
            }
            if let Some(epoch) = next_epoch {
                self.pool.get().await.unwrap().execute(
                    "UPDATE deployment_runtime SET fencing_epoch=$1 WHERE deployment_token='merge-fixture'",
                    &[&epoch],
                ).await.unwrap();
                self.pool
                    .rebind_fence(WriteFence::new("merge-fixture", epoch));
            }
            Ok(PolicyOutcome::Allow)
        })
    }
}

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
    policy: Arc<AdmissionPolicy>,
    pool: Arc<Pool>,
    root: PathBuf,
    _home: TempDir,
    _database: gobby_test_support::database::RunDatabase,
}

impl Gateway {
    fn open() -> Result<Self> {
        Self::with_model(None)
    }

    fn with_model(model: Option<Arc<Model>>) -> Result<Self> {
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
            "INSERT INTO deployment_runtime (deployment_token,fencing_epoch,grant_signing_secret)
               VALUES ('merge-fixture',1,'fixture-signing-placeholder');
             INSERT INTO users (id,email,name,password_hash) VALUES ('{USER}','merge@example.test','Fixture','fixture');
             INSERT INTO machines (id,hostname,owner_user_id) VALUES ('{MACHINE}','merge-fixture','{USER}');
             INSERT INTO projects (id,name) VALUES ('{PROJECT}','merge-fixture');
             INSERT INTO sessions (id,external_id,machine_id,source,project_id,status)
               VALUES ('{SESSION}','merge-fixture','{MACHINE}','test','{PROJECT}','active');"
        ))?;
        db.execute(
            "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name,base_branch,status,agent_session_id)
             VALUES ($1,$2,$3,$4,'trunk','synthetic-side','active',$5)",
            &[&Uuid::parse_str(WORKTREE)?, &Uuid::parse_str(PROJECT)?, &Uuid::parse_str(MACHINE)?, &root.to_str().expect("fixture path"), &Uuid::parse_str(SESSION)?],
        )?;
        drop(db);
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-merge-gateway".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new("merge-fixture", 1)),
        );
        let mut services = Extensions::new();
        services.insert(TemplatesHome(path));
        if let Some(model) = model {
            services.insert(model as Arc<dyn gobby_source::merge::MergeResolver>);
        }
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            pool: Arc::clone(&pool),
            services: &mut services,
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
        })?;
        let keys = MERGE_TOOLS.map(|(tool, _)| ToolKey::new(SERVER, tool));
        let policy = Arc::new(AdmissionPolicy {
            pool: Arc::clone(&pool),
            next_owner: Default::default(),
            next_epoch: Default::default(),
        });
        let table = gobby_daemon::serve::backend_table(&registry, &keys, Some(policy.clone()))?;
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(Arc::clone(&pool))),
        );
        let entry = CallEntry::new(
            Arc::new(tools),
            Arc::new(Registry::new()),
            Arc::new(NativeOnly),
        );
        Ok(Self {
            entry,
            policy,
            pool,
            root,
            _home: home,
            _database: database,
        })
    }

    async fn call(&self, tool: &str, args: &Value) -> Value {
        self.call_as(tool, args, [SESSION, SESSION, PROJECT, MACHINE], true)
            .await
    }

    async fn call_as(
        &self,
        tool: &str,
        args: &Value,
        [dispatch_session, session, project, machine]: [&str; 4],
        verified: bool,
    ) -> Value {
        let (mut inbound, ()) = Request::new(()).into_parts();
        inbound
            .extensions
            .insert(Admission::Admitted(Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: session.into(),
                project_id: project.into(),
                machine_id: machine.into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            })));
        if verified {
            inbound.extensions.insert(VerifiedCredential::Bearer {
                authorization: HeaderValue::from_static("Bearer fixture-session-token"),
                bound: HeaderMap::new(),
            });
        }
        self.pool
            .capture_fence()
            .scope(self.entry.call(EntryCall {
                inbound: &inbound,
                scope: None,
                call_id: None,
                session_ref: dispatch_session,
                project: Some(PROJECT),
                call: CanonicalCall {
                    server: SERVER.into(),
                    tool: tool.into(),
                    arguments: args.as_object().expect("recorded arguments").clone(),
                },
            }))
            .await
            .expect("registered dispatch session")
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
    let other = other.to_string();
    let foreign = Uuid::new_v4().to_string();
    let foreign_machine = Uuid::parse_str(&foreign)?;
    db.execute(
        "INSERT INTO machines (id,hostname,owner_user_id) VALUES ($1,'foreign-machine',$2)",
        &[&foreign_machine, &Uuid::parse_str(USER)?],
    )?;
    for (dispatch, session, project, machine, verified) in [
        (other.as_str(), other.as_str(), PROJECT, MACHINE, true),
        (SESSION, other.as_str(), PROJECT, MACHINE, true),
        (SESSION, SESSION, foreign.as_str(), MACHINE, true),
        (SESSION, SESSION, PROJECT, foreign.as_str(), true),
        (SESSION, SESSION, PROJECT, MACHINE, false),
    ] {
        let refused = runtime.block_on(gateway.call_as(
            "merge_start",
            &args,
            [dispatch, session, project, machine],
            verified,
        ));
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
    }
    let session = Uuid::parse_str(SESSION)?;
    let machine = Uuid::parse_str(MACHINE)?;
    let user = Uuid::parse_str(USER)?;
    let wrong_owner = Uuid::new_v4();
    db.execute(
        "INSERT INTO users (id,email,name,password_hash) VALUES ($1,'other@example.test','Other','fixture')",
        &[&wrong_owner],
    )?;
    for (status, owner) in [("expired", user), ("active", wrong_owner)] {
        db.execute(
            "UPDATE sessions SET status=$1 WHERE id=$2",
            &[&status, &session],
        )?;
        *gateway.policy.next_owner.lock().unwrap() = Some(owner);
        let refused = runtime.block_on(gateway.call("merge_start", &args));
        assert_eq!(
            db.query_one(
                "SELECT owner_user_id FROM machines WHERE id=$1",
                &[&machine]
            )?
            .get::<_, Uuid>(0),
            owner
        );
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
    }
    db.execute(
        "UPDATE machines SET owner_user_id=$1 WHERE id=$2",
        &[&user, &machine],
    )?;
    db.execute(
        "UPDATE deployment_runtime SET fencing_epoch=2 WHERE deployment_token='merge-fixture'",
        &[],
    )?;
    let stale = runtime.block_on(gateway.call("merge_start", &args));
    assert_eq!(stale["success"], false, "{stale}");
    assert!(stale["error_code"].is_string(), "{stale}");
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read_to_string(root.join("README.md"))?, "trunk\n");
    assert!(!root.join(".git/MERGE_HEAD").exists());
    assert_eq!(
        db.query_one("SELECT count(*) FROM merge_resolutions", &[])?
            .get::<_, i64>(0),
        0
    );
    gateway
        .pool
        .rebind_fence(WriteFence::new("merge-fixture", 2));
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
    let result = git(root, &["rev-parse", "HEAD"])?;
    assert_eq!(applied["commit_sha"], result);
    assert_eq!(git(root, &["rev-parse", "HEAD^1"])?, head);
    assert_eq!(
        git(root, &["rev-parse", "HEAD^2"])?,
        git(root, &["rev-parse", "synthetic-incoming"])?
    );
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

fn incoming(gateway: &Gateway, conflict: bool) -> Result<String> {
    let root = &gateway.root;
    git(
        root,
        &["switch", "-c", "synthetic-incoming", "synthetic-side"],
    )?;
    fs::create_dir(root.join("synthetic"))?;
    fs::write(root.join("synthetic/change.txt"), "new\n")?;
    fs::write(root.join("synthetic/other.txt"), "other\n")?;
    if conflict {
        fs::write(root.join("README.md"), "incoming\n")?;
    }
    git(root, &["add", "README.md", "synthetic"])?;
    git(root, &["commit", "-m", "synthetic-incoming"])?;
    let oid = git(root, &["rev-parse", "HEAD"])?;
    git(root, &["switch", "trunk"])?;
    Ok(oid)
}

fn start_args() -> Result<Value> {
    let mut args =
        recorded!("merge_start_conflicting_resolution")["invocation"]["arguments"].clone();
    args["worktree_id"] = json!(WORKTREE);
    Ok(args)
}

#[test]
fn merge_verification_runs_only_the_configured_command_in_the_checkout() -> Result<()> {
    let gateway = Gateway::open()?;
    register_verification(
        &gateway,
        json!({"build": "/bin/pwd", "unit_tests": "pytest", "custom": {"argv": "/bin/echo README.m?"}}),
    )?;
    let local_marker = gateway.root.join(".gobby");
    fs::create_dir(&local_marker)?;
    fs::write(
        local_marker.join("project.json"),
        verification_marker(json!({"build": "/bin/pwd -P"})).to_string(),
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let run = |command| {
        runtime.block_on(gateway.call(
            "verify_in_worktree",
            &json!({"worktree_id": WORKTREE, "command": command, "timeout": 5}),
        ))
    };

    let admitted = run("/bin/pwd");
    assert_eq!(admitted["exit_code"], 0, "{admitted}");
    assert_eq!(admitted["stdout"], format!("{}\n", gateway.root.display()));
    assert_eq!(admitted["stderr"], "");
    assert!(admitted.get("stdout_truncated").is_none());
    assert!(admitted.get("stderr_truncated").is_none());
    let literal = run("/bin/echo README.m?");
    assert_eq!(literal["exit_code"], 0, "{literal}");
    assert_eq!(literal["stdout"], "README.m?\n", "{literal}");
    let altered = run("/bin/pwd -P");
    assert_eq!(altered["success"], false, "{altered}");
    assert_eq!(altered["failure_category"], "code");
    assert!(altered.get("exit_code").is_none(), "{altered}");
    let undeclared = run("/bin/pwd -L");
    assert_eq!(undeclared["success"], false, "{undeclared}");
    assert!(undeclared.get("exit_code").is_none(), "{undeclared}");
    let unscoped = run("pytest");
    assert_eq!(
        unscoped,
        recorded!("verify_in_worktree_unscoped_test")["response"]
    );
    Ok(())
}

fn verification_marker(commands: Value) -> Value {
    json!({
        "id": PROJECT,
        "verification": commands,
        "validation_detection": {"custom_matchers": [{
            "id": "fixture-build",
            "label": "Fixture build commands",
            "categories": ["build"],
            "prefixes": ["/bin/pwd", "make -f Verify.mk", "/usr/bin/perl -e"],
        }]},
    })
}

fn register_verification(gateway: &Gateway, commands: Value) -> Result<()> {
    let primary = gateway._home.path().canonicalize()?.join("primary");
    fs::create_dir_all(primary.join(".gobby"))?;
    fs::write(
        primary.join(".gobby/project.json"),
        verification_marker(commands).to_string(),
    )?;
    connect_readwrite_without_grant(gateway._database.url())?.execute(
        "INSERT INTO project_checkouts (machine_id,project_id,root_path) VALUES ($1,$2,$3)",
        &[
            &Uuid::parse_str(MACHINE)?,
            &Uuid::parse_str(PROJECT)?,
            &primary.to_str().expect("fixture path"),
        ],
    )?;
    Ok(())
}

#[test]
fn merge_verification_requires_a_test_target_beyond_option_values() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let gateway = Gateway::open()?;
    let fixture = gateway.root.join("pytest");
    fs::write(&fixture, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n")?;
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700))?;
    let options_only = "./pytest --maxfail 1";
    let scoped = "./pytest --maxfail 1 tests/test_fixture.py";
    register_verification(
        &gateway,
        json!({"unit_tests": options_only, "custom": {"scoped": scoped}}),
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let run = |command| {
        runtime.block_on(gateway.call(
            "verify_in_worktree",
            &json!({"worktree_id": WORKTREE, "command": command, "timeout": 5}),
        ))
    };
    let refused = run(options_only);
    assert_eq!(
        refused,
        recorded!("verify_in_worktree_unscoped_test")["response"]
    );
    let admitted = run(scoped);
    assert_eq!(admitted["exit_code"], 0, "{admitted}");
    assert_eq!(admitted["stdout"], "--maxfail\n1\ntests/test_fixture.py\n");
    Ok(())
}

#[test]
fn merge_verification_looks_up_bare_names_only_in_absolute_path_entries() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    const PATH_FIXTURE: &str = "GOBBY_MERGE_TEST_LOOKUP_CHILD";
    if std::env::var_os(PATH_FIXTURE).is_none() {
        // Keep the synthetic PATH local to a fresh test process.
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "mcp_registry_hook::mcp_merge::merge_verification_looks_up_bare_names_only_in_absolute_path_entries",
                "--nocapture",
            ])
            .env("PATH", ":lookup-fixtures:/usr/bin:/bin")
            .env(PATH_FIXTURE, "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
        return Ok(());
    }

    let gateway = Gateway::open()?;
    let fixtures = gateway.root.join("lookup-fixtures");
    fs::create_dir(&fixtures)?;
    let shadowed = "printf expected";
    let missing = "gobby-merge-missing-fixture";
    let effective_path = "/usr/bin/perl -e 'print $ENV{PATH}'";
    for entry in [gateway.root.join("printf"), fixtures.join(missing)] {
        fs::write(&entry, "#!/bin/sh\nprintf shadowed\n")?;
        fs::set_permissions(entry, fs::Permissions::from_mode(0o755))?;
    }
    register_verification(
        &gateway,
        json!({"custom": {"stdout": shadowed, "missing": missing, "path": effective_path}}),
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let run = |command| {
        runtime.block_on(gateway.call(
            "verify_in_worktree",
            &json!({"worktree_id": WORKTREE, "command": command}),
        ))
    };
    let found = run(shadowed);
    let refused = run(missing);
    assert_eq!(
        json!([found["exit_code"], found["stdout"], refused["error_code"]]),
        json!([0, "expected", "verification_executable_not_found"]),
        "found: {found}, refused: {refused}",
    );
    let child_path = run(effective_path);
    assert_eq!(child_path["exit_code"], 0, "{child_path}");
    assert_eq!(child_path["stdout"], "/usr/bin:/bin", "{child_path}");
    Ok(())
}

#[test]
fn merge_verification_checks_checkout_relative_executable_paths() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let gateway = Gateway::open()?;
    let local = gateway.root.join("verify-local");
    let outside_root = tempfile::tempdir()?;
    let outside = outside_root.path().join("verify-outside");
    for fixture in [&local, &outside] {
        fs::write(fixture, "#!/bin/sh\nprintf '%s' \"$1\"\n")?;
        fs::set_permissions(fixture, fs::Permissions::from_mode(0o755))?;
    }
    fs::create_dir(gateway.root.join("nested"))?;
    symlink("verify-local", gateway.root.join("within"))?;
    symlink(outside, gateway.root.join("outside"))?;
    let direct = "./verify-local direct";
    let within = "./within within";
    let parent = "./nested/../verify-local parent";
    let escaping = "./outside outside";
    register_verification(
        &gateway,
        json!({"custom": {"direct": direct, "within": within, "parent": parent, "escaping": escaping}}),
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let run = |command| {
        runtime.block_on(gateway.call(
            "verify_in_worktree",
            &json!({"worktree_id": WORKTREE, "command": command}),
        ))
    };
    let direct = run(direct);
    let within = run(within);
    let parent = run(parent);
    let escaping = run(escaping);
    assert_eq!(
        json!([
            [direct["exit_code"], direct["stdout"]],
            [within["exit_code"], within["stdout"]],
            [parent["error_code"], parent["exit_code"]],
            [escaping["error_code"], escaping["exit_code"]],
        ]),
        json!([
            [0, "direct"],
            [0, "within"],
            ["verification_executable_outside_checkout", null],
            ["verification_executable_outside_checkout", null],
        ]),
        "direct: {direct}, within: {within}, parent: {parent}, escaping: {escaping}",
    );
    Ok(())
}

#[test]
fn merge_verification_bounds_output_and_cleans_up_timed_out_children() -> Result<()> {
    let gateway = Gateway::open()?;
    let env_names = r#"/usr/bin/perl -e 'print "$_\n" for sort keys %ENV'"#;
    let output_command = "/usr/bin/make -f Verify.mk output";
    register_verification(
        &gateway,
        json!({
            "build": output_command,
            "custom": {"environment": env_names, "timeout": "make -f Verify.mk timeout"},
        }),
    )?;
    fs::write(
        gateway.root.join("Verify.mk"),
        concat!(
            "output:\n",
            "\t@head -c 1048576 /dev/zero | tr '\\000' x\n",
            "\t@head -c 1048576 /dev/zero | tr '\\000' y >&2\n",
            "timeout:\n",
            "\t@touch verification-started\n",
            "\t@(sleep 5; touch verification-finished) & wait\n",
        ),
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let run = |command, timeout| {
        runtime.block_on(gateway.call(
            "verify_in_worktree",
            &json!({"worktree_id": WORKTREE, "command": command, "timeout": timeout}),
        ))
    };
    assert!(std::env::var_os("DATABASE_URL").is_some());
    let environment = run(env_names, 5);
    assert_eq!(environment["exit_code"], 0, "{environment}");
    let names = environment["stdout"]
        .as_str()
        .context("environment names")?;
    assert!(names.lines().any(|name| name == "PATH"), "{names}");
    assert!(
        names.lines().all(|name| matches!(
            name,
            "HOME" | "LANG" | "LC_ALL" | "PATH" | "TERM" | "TMPDIR"
        )),
        "{names}"
    );
    let output = run(output_command, 5);
    assert_eq!(output["exit_code"], 0, "{output}");
    assert_eq!(output["stdout_truncated"], true);
    assert_eq!(output["stderr_truncated"], true);
    for (stream, expected_byte) in [("stdout", b'x'), ("stderr", b'y')] {
        let captured = output[stream].as_str().context("captured stream")?;
        assert_eq!(captured.len(), 64 * 1024, "{stream}");
        assert!(captured.bytes().all(|byte| byte == expected_byte));
    }
    let control = run("make -f Verify.mk timeout", 10);
    assert_eq!(control["exit_code"], 0, "{control}");
    fs::remove_file(gateway.root.join("verification-started"))?;
    fs::remove_file(gateway.root.join("verification-finished"))?;

    let timeout_args = json!({
        "worktree_id": WORKTREE, "command": "make -f Verify.mk timeout", "timeout": 3,
    });
    let (timed_out, unlocked) = runtime.block_on(async {
        tokio::join!(gateway.call("verify_in_worktree", &timeout_args), async {
            tokio::time::timeout(Duration::from_millis(2_500), async {
                let mut observations = tokio::time::interval(Duration::from_millis(10));
                while !gateway.root.join("verification-started").is_file() {
                    observations.tick().await;
                }
                let observed = tokio::time::Instant::now();
                gateway
                    .pool
                    .get()
                    .await?
                    .query_one(
                        "SELECT id FROM worktrees WHERE id=$1 FOR UPDATE NOWAIT",
                        &[&Uuid::parse_str(WORKTREE)?],
                    )
                    .await?;
                anyhow::Ok(observed)
            })
            .await
            .context("verification child did not start")?
        })
    });
    let started_at =
        unlocked.context("verification must release the worktree row lock before starting")?;
    assert_eq!(timed_out["failure_category"], "timeout", "{timed_out}");
    assert_eq!(timed_out["timed_out"], true);
    assert!(gateway.root.join("verification-started").is_file());
    // A surviving descendant would write its marker five seconds after launch.
    let late_write = runtime.block_on(async {
        tokio::time::timeout_at(started_at + Duration::from_secs(6), async {
            let mut observations = tokio::time::interval(Duration::from_millis(10));
            while !gateway.root.join("verification-finished").exists() {
                observations.tick().await;
            }
        })
        .await
    });
    assert!(late_write.is_err(), "a timed-out child survived");
    assert!(!gateway.root.join("verification-finished").exists());
    Ok(())
}

#[test]
fn merge_start_uses_the_hunk_tier_for_a_new_conflict() -> Result<()> {
    let combined = "Synthetic combined content.\n";
    let model = Arc::new(Model::default());
    model.answers.lock().unwrap().push(Some(combined.into()));
    let gateway = Gateway::with_model(Some(model.clone()))?;
    incoming(&gateway, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    assert_eq!(model.prompts.lock().unwrap().len(), 1, "{started}");
    assert_eq!(started["success"], false, "{started}");
    assert_eq!(started["tier"], "conflict_only_ai");
    assert_eq!(started["needs_human_review"], false);
    assert_eq!(started["resolved_files"], json!(["README.md"]));
    assert_eq!(started["next_step"], "merge_apply", "{started}");
    let status = runtime.block_on(gateway.call(
        "merge_status",
        &json!({"resolution_id": started["resolution_id"], "include_content": true}),
    ));
    assert_eq!(status["pending_count"], 0, "{status}");
    assert_eq!(status["resolution"]["status"], "pending", "{status}");
    assert_eq!(status["conflicts"][0]["resolved_content"], combined);
    assert_eq!(
        git(&gateway.root, &["diff", "--name-only", "--diff-filter=U"])?,
        "README.md"
    );
    let unmerged = fs::read_to_string(gateway.root.join("README.md"))?;
    assert!(unmerged.contains("<<<<<<<") && unmerged.contains("trunk"));
    assert!(unmerged.contains(">>>>>>>") && unmerged.contains("incoming"));
    assert!(!unmerged.contains(combined));
    let prompts = model.prompts.lock().unwrap();
    assert!(prompts[0].contains("trunk") && prompts[0].contains("incoming"));
    assert!(!prompts[0].contains("synthetic/other.txt"));
    Ok(())
}

#[test]
fn merge_apply_refuses_a_conflict_changed_after_model_resolution() -> Result<()> {
    let answer = "Synthetic combined content.\n";
    let model = Arc::new(Model::default());
    let gateway = Gateway::with_model(Some(model.clone()))?;
    incoming(&gateway, true)?;
    let root = &gateway.root;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    let id = json!({"resolution_id": started["resolution_id"]});
    let status = runtime.block_on(gateway.call("merge_status", &id));
    assert_eq!(status["pending_count"], 1, "{status}");
    let file = root.join("README.md");
    let original = fs::read_to_string(&file)?;
    let changed = original.replacen("trunk", "edited fixture", 1);
    assert_ne!(original, changed);
    model.answers.lock().unwrap().push(Some(answer.into()));
    let resolved = runtime.block_on(gateway.call(
        "merge_resolve",
        &json!({"conflict_id": status["conflicts"][0]["id"], "use_ai": true}),
    ));
    assert_eq!(resolved["conflict"]["status"], "resolved", "{resolved}");
    assert_eq!(resolved["conflict"]["resolved_content"], answer);
    assert_eq!(fs::read_to_string(&file)?, original);

    let index = fs::read(root.join(".git/index"))?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let target = git(root, &["rev-parse", "MERGE_HEAD"])?;
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    let snapshot = |db: &mut postgres::Client| -> Result<Value> {
        Ok(db.query_one("SELECT jsonb_build_array(to_jsonb(r),to_jsonb(c)) FROM merge_resolutions r JOIN merge_conflicts c ON c.resolution_id=r.id", &[])?.get(0))
    };
    let before = snapshot(&mut db)?;
    fs::write(&file, &changed)?;
    let refused = runtime.block_on(gateway.call("merge_apply", &id));
    assert_eq!(
        refused["error_code"], "git_execution_unavailable",
        "{refused}"
    );
    assert!(refused.get("commit_sha").is_none(), "{refused}");
    assert_eq!(fs::read_to_string(&file)?, changed);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(root, &["rev-parse", "MERGE_HEAD"])?, target);
    assert_eq!(snapshot(&mut db)?, before);

    fs::write(&file, original)?;
    let applied = runtime.block_on(gateway.call("merge_apply", &id));
    let commit = git(root, &["rev-parse", "HEAD"])?;
    assert_ne!(commit, head);
    assert_eq!(applied["commit_sha"], commit, "{applied}");
    assert_eq!(fs::read_to_string(&file)?, answer);
    Ok(())
}

#[test]
fn merge_resolve_falls_back_to_the_whole_file_after_an_invalid_hunk_reply() -> Result<()> {
    let model = Arc::new(Model::default());
    let gateway = Gateway::with_model(Some(model.clone()))?;
    let unrelated_text = "synthetic unconflicted private marker";
    fs::write(gateway.root.join("unconflicted.txt"), unrelated_text)?;
    git(&gateway.root, &["add", "unconflicted.txt"])?;
    git(&gateway.root, &["commit", "-m", "unconflicted fixture"])?;
    incoming(&gateway, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    let status_args = json!({"resolution_id": started["resolution_id"], "include_content": true});
    let status = runtime.block_on(gateway.call("merge_status", &status_args));
    let conflict = status["conflicts"][0]["id"]
        .as_str()
        .context("pending conflict")?;
    let index = fs::read(gateway.root.join(".git/index"))?;
    let file = fs::read(gateway.root.join("README.md"))?;
    let resolve_args = json!({"conflict_id": conflict, "use_ai": true});
    let failed = runtime.block_on(gateway.call("merge_resolve", &resolve_args));
    assert_eq!(failed["needs_human_review"], true, "{failed}");
    assert_eq!(
        runtime.block_on(gateway.call("merge_status", &status_args)),
        status
    );
    assert_eq!(fs::read(gateway.root.join(".git/index"))?, index);
    assert_eq!(fs::read(gateway.root.join("README.md"))?, file);
    let combined = "Synthetic whole-file resolution.\n";
    model.prompts.lock().unwrap().clear();
    model.answers.lock().unwrap().extend([
        Some(combined.to_owned()),
        Some("<<<<<<< HEAD\ninvalid hunk".to_owned()),
    ]);

    let result = runtime.block_on(gateway.call("merge_resolve", &resolve_args));
    assert_eq!(result["conflict"]["status"], "resolved", "{result}");
    assert_eq!(result["tier"], "full_file_ai");
    assert_eq!(result["conflict"]["resolved_content"], combined);
    let prompts = model.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].contains("---HUNK SEPARATOR---"));
    assert!(prompts[1].contains("README.md"));
    assert!(
        prompts
            .iter()
            .all(|prompt| !prompt.contains(unrelated_text))
    );
    assert_eq!(fs::read(gateway.root.join(".git/index"))?, index);
    assert_eq!(fs::read(gateway.root.join("README.md"))?, file);
    Ok(())
}

/// Each waiting lock in the fixture database with its holder's state; no statement text.
fn blocked_backends(url: &str) -> Result<Option<String>> {
    let mut db = connect_readwrite_without_grant(url)?;
    db.batch_execute("SET statement_timeout = '3s'")?;
    Ok(db
        .query_one(
            "SELECT string_agg(concat_ws(' ', 'lock', l.locktype, l.mode, 'holder', b.pid,
                      b.application_name, b.state, b.wait_event_type, b.wait_event), '; ')
             FROM pg_stat_activity w
             CROSS JOIN LATERAL unnest(pg_blocking_pids(w.pid)) AS holder(pid)
             JOIN pg_stat_activity b ON b.pid = holder.pid
             LEFT JOIN pg_locks l ON l.pid = w.pid AND NOT l.granted
             WHERE w.datname = current_database()",
            &[],
        )?
        .get(0))
}

#[test]
fn a_fence_held_during_the_model_call_fails_the_lease_check() -> Result<()> {
    let error = merge_loses_model_authority("merge_start", true).unwrap_err();
    let text = format!("{error:#}");
    eprintln!("{text}");
    assert!(
        text.contains("model must run without holding the deployment fence"),
        "{text}"
    );
    assert!(text.contains("idle in transaction"), "{text}");
    Ok(())
}

fn merge_loses_model_authority(tool: &str, fence_held: bool) -> Result<Value> {
    let model = Arc::new(Model::default());
    let gateway = Gateway::with_model(Some(model.clone()))?;
    incoming(&gateway, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let args = if tool == "merge_start" {
        start_args()?
    } else {
        let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
        let status = runtime.block_on(gateway.call(
            "merge_status",
            &json!({"resolution_id": started["resolution_id"]}),
        ));
        json!({"conflict_id": status["conflicts"][0]["id"], "use_ai": true})
    };
    let pause = ModelPause::default();
    let entered = pause.entered.clone();
    let resume = pause.resume.clone();
    *model.pause.lock().unwrap() = Some(pause);
    model
        .answers
        .lock()
        .unwrap()
        .push(Some("Synthetic post-revocation response.\n".into()));
    let mut holder = connect_readwrite_without_grant(gateway._database.url())?;
    if fence_held {
        holder.batch_execute(
            "BEGIN; SELECT 1 FROM deployment_runtime
             WHERE deployment_token='merge-fixture' FOR SHARE",
        )?;
    }

    let started = std::time::Instant::now();
    let (reply, snapshot) = runtime.block_on(async {
        tokio::join!(gateway.call(tool, &args), async {
            let snapshot = async {
                tokio::time::timeout(Duration::from_secs(30), entered.notified())
                    .await
                    .context("model was not called")?;
                eprintln!("{tool}: model called after {:.2?}", started.elapsed());
                let rotation = async {
                    let index = fs::read(gateway.root.join(".git/index"))?;
                    let file = fs::read(gateway.root.join("README.md"))?;
                    let updated = gateway.pool.get().await?.execute(
                        "UPDATE deployment_runtime SET fencing_epoch=2 WHERE deployment_token='merge-fixture'",
                        &[],
                    ).await?;
                    assert_eq!(updated, 1);
                    gateway.pool.rebind_fence(WriteFence::new("merge-fixture", 2));
                    anyhow::Ok((index, file))
                };
                tokio::pin!(rotation);
                match tokio::time::timeout(Duration::from_secs(3), &mut rotation).await {
                    Ok(done) => done,
                    Err(elapsed) => {
                        // The rotation is still pending here, so its blocker is visible.
                        let url = gateway._database.url().to_owned();
                        let blockers = tokio::time::timeout(
                            Duration::from_secs(5),
                            tokio::task::spawn_blocking(move || blocked_backends(&url)),
                        )
                        .await;
                        Err(elapsed).with_context(|| {
                            format!(
                                "model must run without holding the deployment fence; blocked: {blockers:?}"
                            )
                        })
                    }
                }
            }
            .await;
            resume.notify_one();
            snapshot
        })
    });
    let (index, file) = snapshot?;
    assert_eq!(fs::read(gateway.root.join(".git/index"))?, index);
    assert_eq!(fs::read(gateway.root.join("README.md"))?, file);
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    let row = db.query_one(
        "SELECT status,resolved_content,resolution_id FROM merge_conflicts",
        &[],
    )?;
    assert_eq!(row.get::<_, String>(0), "pending");
    assert_eq!(row.get::<_, Option<String>>(1), None);
    if tool == "merge_start" {
        assert_eq!(
            reply["resolution_id"],
            row.get::<_, Uuid>(2).to_string(),
            "{reply}"
        );
    }
    Ok(reply)
}

#[test]
fn merge_start_does_not_store_a_model_answer_after_lease_rotation() -> Result<()> {
    let reply = merge_loses_model_authority("merge_start", false)?;
    assert_eq!(reply["next_step"], "merge_status", "{reply}");
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["error_code"], "checkout_refused", "{reply}");
    assert_eq!(reply["error"], "Checkout authority refused", "{reply}");
    assert_eq!(
        reply["message"],
        "The merge started. Inspect it with merge_status or end it with merge_abort.",
        "{reply}"
    );
    Ok(())
}

#[test]
fn merge_resolve_does_not_store_a_model_answer_after_lease_rotation() -> Result<()> {
    let reply = merge_loses_model_authority("merge_resolve", false)?;
    assert_eq!(reply["success"], false, "{reply}");
    Ok(())
}

#[test]
fn merge_resolve_refuses_a_symlink_before_sending_any_file_text() -> Result<()> {
    let model = Arc::new(Model::default());
    let gateway = Gateway::with_model(Some(model.clone()))?;
    incoming(&gateway, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    let status = runtime.block_on(gateway.call(
        "merge_status",
        &json!({"resolution_id": started["resolution_id"]}),
    ));
    let outside = gateway._home.path().join("outside.txt");
    fs::write(&outside, b"synthetic private fixture text\n")?;
    let path = gateway.root.join("README.md");
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink(&outside, &path)?;
    model.prompts.lock().unwrap().clear();

    let refused = runtime.block_on(gateway.call(
        "merge_resolve",
        &json!({"conflict_id": status["conflicts"][0]["id"], "use_ai": true}),
    ));
    assert_eq!(refused["success"], false, "{refused}");
    assert!(model.prompts.lock().unwrap().is_empty());
    assert_eq!(fs::read(outside)?, b"synthetic private fixture text\n");
    assert!(fs::symlink_metadata(path)?.is_symlink());
    Ok(())
}

#[test]
fn clean_start_apply_and_ancestor_reuse_preserve_exact_parents() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let target = incoming(&gateway, false)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let args = start_args()?;
    let started = runtime.block_on(gateway.call("merge_start", &args));
    assert_eq!(
        started["tier"],
        recorded!("merge_start_clean_resolution")["response"]["result"]["tier"],
        "{started}"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(root, &["rev-parse", "ORIG_HEAD"])?, head);
    assert_eq!(git(root, &["rev-parse", "MERGE_HEAD"])?, target);
    assert_eq!(
        git(root, &["diff", "--cached", "--name-only"])?,
        "synthetic/change.txt\nsynthetic/other.txt"
    );
    let id = json!({"resolution_id":started["resolution_id"]});
    let applied = runtime.block_on(gateway.call("merge_apply", &id));
    let result = git(root, &["rev-parse", "HEAD"])?;
    assert_eq!(applied["commit_sha"], result, "{applied}");
    assert_eq!(
        git(root, &["rev-list", "--parents", "-1", "HEAD"])?,
        format!("{result} {head} {target}")
    );
    git(root, &["merge-base", "--is-ancestor", &target, "HEAD"])?;
    assert!(!root.join(".git/MERGE_HEAD").exists());
    let reused = runtime.block_on(gateway.call("merge_start", &args));
    assert_eq!(reused["reused_resolution"], true, "{reused}");
    assert_eq!(reused["resolution_id"], started["resolution_id"]);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, result);
    Ok(())
}

#[test]
fn conflict_continuations_recheck_authority_and_abort_restores_checkout() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let target = incoming(&gateway, true)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let args = start_args()?;
    let started = runtime.block_on(gateway.call("merge_start", &args));
    let id = json!({"resolution_id":started["resolution_id"]});
    let status = runtime.block_on(gateway.call("merge_status", &id));
    let conflict = &status["conflicts"][0]["id"];
    assert_eq!(status["pending_count"], 1, "{status}");
    assert!(status["conflicts"][0].get("ours_content").is_none());
    let full = runtime.block_on(gateway.call(
        "merge_status",
        &json!({"resolution_id":id["resolution_id"],"include_content":true}),
    ));
    assert_eq!(full["conflicts"][0]["ours_content"], "trunk");
    let inspected =
        runtime.block_on(gateway.call("inspect_merge_state", &json!({"worktree_id":WORKTREE})));
    assert_eq!(inspected["state"], "merging");
    assert_eq!(inspected["active_resolution_id"], id["resolution_id"]);
    let pending = runtime.block_on(gateway.call("merge_apply", &id));
    assert_eq!(
        pending["error"],
        recorded!("merge_apply_pending_conflicts")["response"]["error"]
    );
    assert_eq!(pending["pending_conflicts"][0]["id"], *conflict);
    let mut manual =
        recorded!("merge_resolve_manual_markers_refused")["invocation"]["arguments"].clone();
    manual["conflict_id"] = conflict.clone();
    let refused = runtime.block_on(gateway.call("merge_resolve", &manual));
    assert_eq!(
        refused["error"],
        recorded!("merge_resolve_manual_markers_refused")["response"]["error"]
    );
    let index = fs::read(root.join(".git/index"))?;
    let file = fs::read(root.join("README.md"))?;
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    let snapshot = |db: &mut postgres::Client| -> Result<Value> {
        Ok(db.query_one("SELECT jsonb_build_array(to_jsonb(r),to_jsonb(c)) FROM merge_resolutions r JOIN merge_conflicts c ON c.resolution_id=r.id", &[])?.get(0))
    };
    let before = snapshot(&mut db)?;
    db.execute("UPDATE worktrees SET agent_session_id=NULL", &[])?;
    for (tool, call) in [
        (
            "merge_resolve",
            json!({"conflict_id":conflict,"resolved_content":"replacement\n"}),
        ),
        ("merge_apply", id.clone()),
        ("merge_abort", id.clone()),
    ] {
        let refused = runtime.block_on(gateway.call(tool, &call));
        assert!(refused["error_code"].is_string(), "{tool} {refused}");
        assert_eq!(snapshot(&mut db)?, before);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join("README.md"))?, file);
        assert_eq!(git(root, &["rev-parse", "MERGE_HEAD"])?, target);
    }
    db.execute(
        "UPDATE worktrees SET agent_session_id=$1",
        &[&Uuid::parse_str(SESSION)?],
    )?;
    let aborted = runtime.block_on(gateway.call("merge_abort", &id));
    assert_eq!(
        aborted["message"],
        recorded!("merge_abort_restores_checkout")["response"]["result"]["message"],
        "{aborted}"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read_to_string(root.join("README.md"))?, "trunk\n");
    assert!(!root.join("synthetic/change.txt").exists());
    assert!(!root.join(".git/MERGE_HEAD").exists());
    assert!(git(root, &["status", "--porcelain"])?.is_empty());
    Ok(())
}

#[test]
fn model_replies_are_checked_against_live_hunks_before_storage() -> Result<()> {
    let model = Arc::new(Model::default());
    let gateway = Gateway::with_model(Some(model.clone()))?;
    let root = &gateway.root;
    incoming(&gateway, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    model.prompts.lock().unwrap().clear();
    let id = json!({"resolution_id":started["resolution_id"]});
    let status = runtime.block_on(gateway.call("merge_status", &id));
    let mut args =
        recorded!("merge_resolve_ai_resolves_current_hunks")["invocation"]["arguments"].clone();
    args["conflict_id"] = status["conflicts"][0]["id"].clone();
    let index = fs::read(root.join(".git/index"))?;
    let file = fs::read(root.join("README.md"))?;
    for reply in [
        None,
        Some(""),
        Some("one\n---HUNK SEPARATOR---\ntwo"),
        Some("<<<<<<< HEAD\nmarkers"),
    ] {
        model.answers.lock().unwrap().push(reply.map(str::to_owned));
        let failed = runtime.block_on(gateway.call("merge_resolve", &args));
        assert_eq!(failed["error"], "AI resolution failed", "{failed}");
        assert_eq!(failed["needs_human_review"], true);
        assert_eq!(
            runtime.block_on(gateway.call("merge_status", &id))["pending_count"],
            1
        );
    }
    model
        .answers
        .lock()
        .unwrap()
        .push(Some("Synthetic combined content.\n".into()));
    let resolved = runtime.block_on(gateway.call("merge_resolve", &args));
    let expected = recorded!("merge_resolve_ai_resolves_current_hunks");
    assert_eq!(
        resolved["tier"], expected["response"]["result"]["tier"],
        "{resolved}"
    );
    assert_eq!(
        resolved["conflict"]["resolved_content"],
        expected["response"]["result"]["conflict"]["resolved_content"]
    );
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read(root.join("README.md"))?, file);
    let prompts = model.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 9);
    assert!(prompts[8].contains("---HUNK SEPARATOR---"));
    assert!(
        prompts
            .iter()
            .all(|p| p.contains("trunk") && p.contains("incoming") && !p.contains("other.txt"))
    );
    Ok(())
}

#[test]
fn subset_and_cherry_pick_limit_effects_to_the_registered_checkout() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let target = incoming(&gateway, false)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut args =
        recorded!("merge_subset_commits_only_requested_paths")["invocation"]["arguments"].clone();
    args["worktree_id"] = json!(WORKTREE);
    args["source_branch"] = json!("synthetic-incoming");
    let index = fs::read(root.join(".git/index"))?;
    for path in ["synthetic", "../README.md", ".git/config", "synthetic/*"] {
        let mut invalid = args.clone();
        invalid["paths"] = json!([path]);
        let refused = runtime.block_on(gateway.call("merge_subset", &invalid));
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
        assert!(!root.join("synthetic").exists());
    }
    let result = runtime.block_on(gateway.call("merge_subset", &args));
    assert_eq!(
        result["commit_sha"],
        git(root, &["rev-parse", "HEAD"])?,
        "{result}"
    );
    assert_eq!(
        git(root, &["diff", "--name-only", &head, "HEAD"])?,
        "synthetic/change.txt"
    );
    assert!(!root.join("synthetic/other.txt").exists());
    let picked = runtime.block_on(gateway.call(
        "cherry_pick_into_worktree",
        &json!({"worktree_id":WORKTREE,"commits":[target]}),
    ));
    assert_eq!(picked["applied"], json!([target]), "{picked}");
    assert_eq!(
        git(root, &["diff", "--name-only", "HEAD^", "HEAD"])?,
        "synthetic/other.txt"
    );
    assert!(git(root, &["status", "--porcelain"])?.is_empty());
    Ok(())
}

/// The checkout, the picked commit and their merge base agree on the link. The commit's own
/// parent, which Git compares it with, does not have it.
#[test]
fn a_cherry_pick_whose_parent_differs_in_a_link_is_refused() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let link = root.join("tracked-link");
    let commit = |message: &str| -> Result<String> {
        git(root, &["add", "--all"])?;
        git(root, &["commit", "-m", message])?;
        git(root, &["rev-parse", "HEAD"])
    };
    std::os::unix::fs::symlink("README.md", &link)?;
    let head = commit("link")?;
    git(root, &["switch", "-c", "synthetic-links"])?;
    fs::remove_file(&link)?;
    commit("without the link")?;
    std::os::unix::fs::symlink("README.md", &link)?;
    fs::write(root.join("picked.txt"), "picked\n")?;
    let target = commit("with the link again")?;
    fs::write(root.join("allowed.txt"), "allowed\n")?;
    let allowed = commit("no link change")?;
    git(root, &["switch", "trunk"])?;
    let index = fs::read(root.join(".git/index"))?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pick = |commit: &str| {
        runtime.block_on(gateway.call(
            "cherry_pick_into_worktree",
            &json!({"worktree_id":WORKTREE,"commits":[commit]}),
        ))
    };
    let refused = pick(&target);
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused.to_string().contains("tracked-link"), "{refused}");
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert!(!root.join("picked.txt").exists());
    assert!(!root.join(".git/CHERRY_PICK_HEAD").exists());

    let picked = pick(&allowed);
    assert_eq!(picked["applied"], json!([allowed]), "{picked}");
    assert!(root.join("allowed.txt").exists());
    Ok(())
}

#[test]
fn prediction_reports_conflicts_without_creating_repository_objects() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    incoming(&gateway, true)?;
    let sibling = root.parent().expect("fixture home").join("other-worktree");
    let sibling_path = sibling.to_str().expect("fixture path");
    git(
        root,
        &["worktree", "add", sibling_path, "synthetic-incoming"],
    )?;
    let id = Uuid::new_v4();
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    db.execute(
        "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name,base_branch,status,agent_session_id)
         VALUES ($1,$2,$3,$4,'synthetic-incoming','synthetic-side','active',$5)",
        &[&id,&Uuid::parse_str(PROJECT)?,&Uuid::parse_str(MACHINE)?,&sibling_path,&Uuid::parse_str(SESSION)?],
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let args = json!({"worktree_ids":[WORKTREE,id.to_string()]});
    let before = git(root, &["count-objects", "-v"])?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let reply = runtime.block_on(gateway.call("predict_conflicts", &args));
    assert_eq!(reply["pairs"][0]["clean"], false, "{reply}");
    assert_eq!(reply["pairs"][0]["conflict_files"], json!(["README.md"]));
    assert!(
        reply["target_predictions"]
            .as_array()
            .is_some_and(|values| values.len() == 2 && values.iter().all(|v| v["clean"] == true))
    );
    assert_eq!(git(root, &["count-objects", "-v"])?, before);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert!(!root.join(".git/MERGE_HEAD").exists());
    Ok(())
}

#[test]
fn protection_probe_leaves_bare_origin_and_checkout_unchanged() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let origin = root.parent().expect("fixture home").join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "--bare"])?;
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            origin.to_str().expect("fixture path"),
        ],
    )?;
    let before = git(&origin, &["for-each-ref"])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut args =
        recorded!("probe_branch_protection_bare_origin")["invocation"]["arguments"].clone();
    args["worktree_id"] = json!(WORKTREE);
    let index = fs::read(root.join(".git/index"))?;
    let reply = runtime.block_on(gateway.call("probe_branch_protection", &args));
    assert_eq!(
        reply,
        recorded!("probe_branch_protection_bare_origin")["response"]["result"]
    );
    assert_eq!(git(&origin, &["for-each-ref"])?, before);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert!(git(root, &["status", "--porcelain"])?.is_empty());
    Ok(())
}

fn checkout_before_git_probe() -> Result<Gateway> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    incoming(&gateway, false)?;
    let metadata = root.join(".gobby");
    fs::create_dir(&metadata)?;
    fs::write(
        metadata.join("project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    git(root, &["config", "merge.synthetic.driver", "false"])?;
    Ok(gateway)
}

fn assert_owner_refusal_before_git(competing: bool) -> Result<()> {
    let gateway = checkout_before_git_probe()?;
    let root = &gateway.root;
    let lock = root.join(".gobby/.project.json.lock");
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    let owner = if competing {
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
        Some(other)
    } else {
        None
    };
    db.execute("UPDATE worktrees SET agent_session_id=$1", &[&owner])?;
    let original = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let refused = runtime.block_on(gateway.call("merge_start", &start_args()?));
    assert_eq!(
        (refused["error_code"].as_str(), lock.exists()),
        (Some("checkout_refused"), false),
        "{refused}"
    );
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original);
    assert!(!root.join(".git/MERGE_HEAD").exists());
    assert_eq!(
        db.query_one("SELECT count(*) FROM merge_resolutions", &[])?
            .get::<_, i64>(0),
        0
    );
    Ok(())
}

#[test]
fn unassigned_worktree_refuses_before_metadata_or_git() -> Result<()> {
    assert_owner_refusal_before_git(false)
}

#[test]
fn competing_owner_refuses_before_metadata_or_git() -> Result<()> {
    assert_owner_refusal_before_git(true)
}

#[test]
fn assigned_caller_reaches_guarded_git_configuration() -> Result<()> {
    let gateway = checkout_before_git_probe()?;
    let root = &gateway.root;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let refused = runtime.block_on(gateway.call("merge_start", &start_args()?));
    assert_eq!(
        refused["error_code"], "git_execution_unavailable",
        "{refused}"
    );
    assert!(root.join(".gobby/.project.json.lock").is_file());
    git(root, &["config", "--unset", "merge.synthetic.driver"])?;
    let verified = runtime.block_on(gateway.call(
        "verify_in_worktree",
        &json!({"worktree_id":WORKTREE,"command":"git status --porcelain"}),
    ));
    assert!(verified["exit_code"] == 0, "{verified}");
    Ok(())
}

#[test]
fn rotated_lease_before_git_cannot_adopt_the_new_epoch() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    incoming(&gateway, false)?;
    git(root, &["config", "merge.synthetic.driver", "false"])?;
    let original = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    *gateway.policy.next_epoch.lock().unwrap() = Some(2);
    let refused = runtime.block_on(gateway.call("merge_start", &start_args()?));
    assert_eq!(refused["error_code"], "checkout_refused", "{refused}");
    assert!(refused.get("resolution_id").is_none(), "{refused}");
    assert!(refused.get("next_step").is_none(), "{refused}");
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original);
    assert!(!root.join(".git/MERGE_HEAD").exists());
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    assert_eq!(
        db.query_one("SELECT count(*) FROM merge_resolutions", &[])?
            .get::<_, i64>(0),
        0
    );
    git(root, &["config", "--unset", "merge.synthetic.driver"])?;
    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    assert_eq!(started["tier"], "git_auto", "{started}");
    assert!(root.join(".git/MERGE_HEAD").is_file());
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original);
    Ok(())
}

#[test]
fn legacy_status_refuses_resolution_moved_after_checkout_admission() -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let metadata = root.join(".gobby");
    fs::create_dir(&metadata)?;
    fs::write(
        metadata.join("project.json"),
        json!({"id":PROJECT}).to_string(),
    )?;
    let sidecar = metadata.join(".project.json.lock");
    let original = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    let worktree = Uuid::parse_str(WORKTREE)?;
    let other = Uuid::new_v4();
    let resolution = Uuid::new_v4();
    db.execute(
        "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name,status,agent_session_id)
         SELECT $1,project_id,machine_id,worktree_path || '-other','synthetic-other',status,agent_session_id
         FROM worktrees WHERE id=$2", &[&other,&worktree],
    )?;
    db.execute(
        "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status)
         VALUES ($1,$2,'trunk','synthetic-side','pending')",
        &[&resolution, &worktree],
    )?;
    let mut tx = db.transaction()?;
    tx.query_one(
        "SELECT id FROM worktrees WHERE id=$1 FOR UPDATE",
        &[&worktree],
    )?;
    let reply = std::thread::scope(|threads| -> Result<Value> {
        let status = threads.spawn(|| -> Result<Value> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            Ok(runtime.block_on(gateway.call(
                "merge_status",
                &json!({"resolution_id":resolution.to_string()}),
            )))
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !sidecar.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let opened = sidecar.is_file();
        let moved = if opened {
            tx.execute(
                "UPDATE merge_resolutions SET worktree_id=$1 WHERE id=$2",
                &[&other, &resolution],
            )
        } else {
            Ok(0)
        };
        let committed = tx.commit();
        let reply = status.join().expect("status caller")?;
        moved?;
        committed?;
        anyhow::ensure!(
            opened,
            "status never admitted the original checkout: {reply}"
        );
        Ok(reply)
    })?;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original);
    let row = db.query_one(
        "SELECT worktree_id,git_operation FROM merge_resolutions WHERE id=$1",
        &[&resolution],
    )?;
    assert_eq!(row.get::<_, Uuid>(0), other);
    assert_eq!(row.get::<_, Option<Value>>(1), None);
    Ok(())
}

/// One way an admitted caller loses the authority its merge runs under.
#[derive(Clone, Copy, Debug)]
enum Loss {
    SessionEnd,
    OwnerChange,
    LocalRevoke,
}

impl Loss {
    fn commit_in(self, gateway: &Gateway, mut tx: postgres::Transaction<'_>) -> Result<()> {
        match self {
            Self::SessionEnd => {
                tx.execute(
                    "UPDATE sessions SET status='expired' WHERE id=$1",
                    &[&Uuid::parse_str(SESSION)?],
                )?;
            }
            Self::OwnerChange => {
                let other = Uuid::new_v4();
                tx.execute(
                    "INSERT INTO users (id,email,name,password_hash)
                     VALUES ($1,'other@example.test','Other','fixture')",
                    &[&other],
                )?;
                tx.execute(
                    "UPDATE machines SET owner_user_id=$1 WHERE id=$2",
                    &[&other, &Uuid::parse_str(MACHINE)?],
                )?;
            }
            Self::LocalRevoke => gateway.pool.revoke_fence(),
        }
        Ok(tx.commit()?)
    }
}

fn wait_for_blocked(db: &mut postgres::Client, table: &str, count: i64) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let blocked: i64 = db
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation=$1::text::regclass
                 AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
                &[&table],
            )?
            .get(0);
        if blocked == count {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "{blocked} of {count} expected waiters on {table}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Opens the write end once a Git child waits to read the pipe.
fn open_when_read(pipe: &std::path::Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pipe)
        {
            Err(error)
                if error.raw_os_error() == Some(libc::ENXIO)
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            opened => return Ok(opened?),
        }
    }
}

/// Calls `tool` and commits `loss` while the changing transaction is in the Git reads that stand
/// between its check of the binding and its first changing command.
///
/// The SHARE lock stops the call at the write of its intent. The EXCLUSIVE lock queues behind it,
/// so it is granted when the intent commits and stops the next transaction at the resolution row.
/// Git's own attributes file is then a pipe, so the first attribute read waits for this test. An
/// epoch rotation is no case here: it waits on the shared fence lock until that transaction ends.
fn lose_before_git(
    gateway: &Gateway,
    runtime: &tokio::runtime::Runtime,
    loss: Loss,
    tool: &str,
    args: &Value,
) -> Result<Value> {
    const TABLE: &str = "merge_resolutions";
    let url = gateway._database.url();
    let pipe = gateway.root.join(".git/info/attributes");
    let mut intent = connect_readwrite_without_grant(url)?;
    let mut probe = connect_readwrite_without_grant(url)?;
    std::thread::scope(|threads| {
        // Locks taken in here end before the scope joins its threads, on an error too.
        let mut before_intent = intent.transaction()?;
        before_intent.batch_execute("LOCK TABLE merge_resolutions IN SHARE MODE")?;
        let caller = threads.spawn(|| runtime.block_on(gateway.call(tool, args)));
        wait_for_blocked(&mut probe, TABLE, 1)?;
        let change = threads.spawn(|| -> Result<()> {
            let mut after_intent = connect_readwrite_without_grant(url)?;
            let mut probe = connect_readwrite_without_grant(url)?;
            let mut tx = after_intent.transaction()?;
            tx.batch_execute("LOCK TABLE merge_resolutions IN EXCLUSIVE MODE")?;
            wait_for_blocked(&mut probe, TABLE, 1)?;
            fs::create_dir_all(pipe.parent().expect("attributes folder"))?;
            let made = std::process::Command::new("mkfifo").arg(&pipe).status()?;
            anyhow::ensure!(made.success(), "mkfifo: {made}");
            tx.commit()?;
            let reader = open_when_read(&pipe);
            // Later Git children find no file, and this one reads an empty one.
            fs::remove_file(&pipe)?;
            let _reader = reader?;
            loss.commit_in(gateway, after_intent.transaction()?)
        });
        wait_for_blocked(&mut probe, TABLE, 2)?;
        before_intent.commit()?;
        let changed = change.join().expect("binding change");
        let reply = caller.join().expect("merge caller");
        changed?;
        Ok(reply)
    })
}

/// Starts a conflicting merge and runs `during` while Git has changed the checkout and the
/// transaction still waits to store the conflict.
fn start_with_git_effect(
    gateway: &Gateway,
    during: impl FnOnce(&mut postgres::Client) -> Result<()>,
) -> Result<Value> {
    let url = gateway._database.url();
    let mut gate = connect_readwrite_without_grant(url)?;
    let mut db = connect_readwrite_without_grant(url)?;
    let args = start_args()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::scope(|threads| {
        let mut settlement = gate.transaction()?;
        settlement.batch_execute("LOCK TABLE merge_conflicts IN SHARE MODE")?;
        let caller = threads.spawn(|| runtime.block_on(gateway.call("merge_start", &args)));
        wait_for_blocked(&mut db, "merge_conflicts", 1)?;
        anyhow::ensure!(
            gateway.root.join(".git/MERGE_HEAD").exists(),
            "the caller waits before Git"
        );
        let done = during(&mut db);
        settlement.commit()?;
        let reply = caller.join().expect("merge caller");
        done?;
        Ok(reply)
    })
}

fn intent(gateway: &Gateway) -> Result<Value> {
    Ok(connect_readwrite_without_grant(gateway._database.url())?
        .query_one(
            "SELECT jsonb_build_object('status',r.status,'phase',r.git_operation->>'phase',
                 'conflicts',(SELECT count(*) FROM merge_conflicts)) FROM merge_resolutions r",
            &[],
        )?
        .get(0))
}

fn assert_start_refused_before_git(loss: Loss) -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    incoming(&gateway, true)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let refused = lose_before_git(&gateway, &runtime, loss, "merge_start", &start_args()?)?;
    assert!(!root.join(".git/MERGE_HEAD").exists(), "{loss:?} {refused}");
    assert_eq!(refused["error_code"], "checkout_refused", "{refused}");
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read_to_string(root.join("README.md"))?, "trunk\n");
    assert_eq!(
        intent(&gateway)?,
        json!({"status":"pending","phase":"starting","conflicts":0})
    );
    Ok(())
}

#[test]
fn session_end_before_git_starts_no_merge() -> Result<()> {
    assert_start_refused_before_git(Loss::SessionEnd)
}

#[test]
fn owner_change_before_git_starts_no_merge() -> Result<()> {
    assert_start_refused_before_git(Loss::OwnerChange)
}

#[test]
fn local_revoke_before_git_starts_no_merge() -> Result<()> {
    assert_start_refused_before_git(Loss::LocalRevoke)
}

fn assert_continuation_refused_before_git(tool: &str, phase: &str) -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let target = incoming(&gateway, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let started = runtime.block_on(gateway.call("merge_start", &start_args()?));
    let id = json!({"resolution_id":started["resolution_id"]});
    if tool == "merge_apply" {
        let status = runtime.block_on(gateway.call("merge_status", &id));
        assert_eq!(status["pending_count"], 1, "{status}");
        let resolved = runtime.block_on(gateway.call(
            "merge_resolve",
            &json!({"conflict_id":status["conflicts"][0]["id"],"resolved_content":"both\n"}),
        ));
        assert_eq!(resolved["conflict"]["status"], "resolved", "{resolved}");
    }
    let head = git(root, &["rev-parse", "HEAD"])?;
    let index = fs::read(root.join(".git/index"))?;
    let file = fs::read(root.join("README.md"))?;
    let refused = lose_before_git(&gateway, &runtime, Loss::SessionEnd, tool, &id)?;
    assert_eq!(fs::read(root.join("README.md"))?, file, "{refused}");
    assert_eq!(fs::read(root.join(".git/index"))?, index, "{refused}");
    assert_eq!(refused["error_code"], "checkout_refused", "{refused}");
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(root, &["rev-parse", "MERGE_HEAD"])?, target);
    assert_eq!(
        intent(&gateway)?,
        json!({"status":"pending","phase":phase,"conflicts":1})
    );
    Ok(())
}

#[test]
fn session_end_before_apply_changes_no_file() -> Result<()> {
    assert_continuation_refused_before_git("merge_apply", "applying")
}

#[test]
fn session_end_before_abort_keeps_the_merge() -> Result<()> {
    assert_continuation_refused_before_git("merge_abort", "aborting")
}

fn assert_merge_left_unsettled(loss: Loss) -> Result<()> {
    let gateway = Gateway::open()?;
    let root = &gateway.root;
    let target = incoming(&gateway, true)?;
    let head = git(root, &["rev-parse", "HEAD"])?;
    let reply = start_with_git_effect(&gateway, |db| {
        let tx = db.transaction()?;
        loss.commit_in(&gateway, tx)
    })?;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["error_code"], "merge_unsettled", "{loss:?} {reply}");
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|text| text.contains("may hold an unfinished merge")),
        "{reply}"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(root, &["rev-parse", "MERGE_HEAD"])?, target);
    assert_eq!(
        intent(&gateway)?,
        json!({"status":"pending","phase":"starting","conflicts":0})
    );
    Ok(())
}

#[test]
fn session_end_during_git_leaves_the_merge_unsettled() -> Result<()> {
    assert_merge_left_unsettled(Loss::SessionEnd)
}

#[test]
fn owner_change_during_git_leaves_the_merge_unsettled() -> Result<()> {
    assert_merge_left_unsettled(Loss::OwnerChange)
}

#[test]
fn local_revoke_during_git_leaves_the_merge_unsettled() -> Result<()> {
    assert_merge_left_unsettled(Loss::LocalRevoke)
}

/// Starts a conflicting merge whose Git command fails after it wrote `MERGE_HEAD`, and commits
/// `loss` before that failure.
///
/// Git writes `MERGE_MODE` last. A full pipe in its place holds that write, and closing the only
/// reader fails it. A Git that has not opened the pipe yet fails on the pipe's mode instead.
fn start_with_failing_git(gateway: &Gateway, loss: Option<Loss>) -> Result<Value> {
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let git_dir = gateway.root.join(".git");
    let pipe = git_dir.join("MERGE_MODE");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status()?;
    anyhow::ensure!(made.success(), "mkfifo: {made}");
    let mut held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&pipe)?;
    for chunk in [&[b'x'; 4096][..], b"x"] {
        loop {
            match held.write(chunk) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    let args = start_args()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    std::thread::scope(|threads| {
        let caller = threads.spawn(|| runtime.block_on(gateway.call("merge_start", &args)));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !git_dir.join("MERGE_HEAD").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let lost = loss.map_or(Ok(()), |loss| loss.commit_in(gateway, db.transaction()?));
        let closed = fs::set_permissions(&pipe, fs::Permissions::from_mode(0o000));
        drop(held);
        let reply = caller.join().expect("merge caller");
        lost?;
        closed?;
        Ok(reply)
    })
}

fn assert_failed_start(gateway: &Gateway, target: &str, reply: &Value, code: &str) -> Result<()> {
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["error_code"], code, "{reply}");
    assert_eq!(git(&gateway.root, &["rev-parse", "MERGE_HEAD"])?, target);
    assert_eq!(
        intent(gateway)?,
        json!({"status":"pending","phase":"starting","conflicts":0})
    );
    Ok(())
}

fn assert_failed_git_answers(loss: Option<Loss>, code: &str) -> Result<()> {
    let gateway = Gateway::open()?;
    let target = incoming(&gateway, true)?;
    let reply = start_with_failing_git(&gateway, loss)?;
    assert_failed_start(&gateway, &target, &reply, code)
}

#[test]
fn session_end_during_a_failing_git_command_is_unsettled() -> Result<()> {
    assert_failed_git_answers(Some(Loss::SessionEnd), "merge_unsettled")
}

#[test]
fn local_revoke_during_a_failing_git_command_is_unsettled() -> Result<()> {
    assert_failed_git_answers(Some(Loss::LocalRevoke), "merge_unsettled")
}

#[test]
fn a_failing_git_command_under_current_authority_keeps_its_answer() -> Result<()> {
    assert_failed_git_answers(None, "git_execution_unavailable")
}

/// The merge itself succeeds here. The inspection after it finds no index.
fn assert_failed_inspection_answers(loss: Option<Loss>, code: &str) -> Result<()> {
    let gateway = Gateway::open()?;
    let target = incoming(&gateway, true)?;
    let index = gateway.root.join(".git/index");
    let reply = start_with_git_effect(&gateway, |db| {
        fs::rename(&index, index.with_extension("moved"))?;
        loss.map_or(Ok(()), |loss| loss.commit_in(&gateway, db.transaction()?))
    })?;
    assert_failed_start(&gateway, &target, &reply, code)
}

#[test]
fn session_end_before_a_failing_inspection_is_unsettled() -> Result<()> {
    assert_failed_inspection_answers(Some(Loss::SessionEnd), "merge_unsettled")
}

#[test]
fn a_failing_inspection_under_current_authority_keeps_its_answer() -> Result<()> {
    assert_failed_inspection_answers(None, "git_execution_unavailable")
}

#[test]
fn only_a_worktree_release_waits_for_an_admitted_merge() -> Result<()> {
    let gateway = Gateway::open()?;
    incoming(&gateway, true)?;
    let release = "UPDATE worktrees SET agent_session_id=NULL";
    let started = start_with_git_effect(&gateway, |db| {
        db.batch_execute("SET lock_timeout='500ms'")?;
        let waited = db.execute(release, &[]);
        assert_eq!(
            waited.as_ref().err().and_then(postgres::Error::code),
            Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE),
            "{waited:?}"
        );
        db.execute("UPDATE sessions SET updated_at=now()", &[])?;
        db.execute(
            "INSERT INTO sessions (id,external_id,machine_id,source,project_id,status)
             VALUES (gen_random_uuid(),'unrelated-session',$1,'test',$2,'active')",
            &[&Uuid::parse_str(MACHINE)?, &Uuid::parse_str(PROJECT)?],
        )?;
        Ok(())
    })?;
    assert_eq!(started["needs_human_review"], true, "{started}");
    assert_eq!(
        intent(&gateway)?,
        json!({"status":"pending","phase":"active","conflicts":1})
    );
    let mut db = connect_readwrite_without_grant(gateway._database.url())?;
    assert_eq!(db.execute(release, &[])?, 1);
    Ok(())
}
