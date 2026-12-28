//! The worktree lane's parts: the ports it lends, the registry at Python's SQL on the test hub,
//! the repository reads at Python's project resolution, the pin and the hook setup.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::git_child::{GitExit, run_git};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use tempfile::TempDir;
use time::OffsetDateTime;
use uuid::Uuid;

use super::WorktreeLane;
use super::registry::PgWorktreeRegistry;
use crate::hook_handlers::composer::worktree_ports::{
    CheckoutPin, NativeWorktrees, WorktreeServices,
};
use crate::hook_handlers::worktree::native::{LocalScope, Owner, Registry};
use crate::hook_handlers::worktree::{
    BranchMode, CreateCheckout, CreateProject, Effect, HookScope, PinnedBase, Record, Recovered,
    Recovery, Stage, WitnessUpdate, WorktreePorts, worktree_create, worktree_remove,
};

const HUB: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0001);
const FOREIGN: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0004);
const CALLER: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0010);
const INSIDE: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0011);
const ENDED_SEAT: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0012);
const CLAIMANT: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0013);
const ELSEWHERE: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0014);
const SIBLING: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0015);
const LOCAL_ROW: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0020);
const FOREIGN_ROW: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0021);
const CLAIMED_ROW: Uuid = Uuid::from_u128(0x81f7_0000_0000_4000_8000_0000_0000_0022);

const OWNER: Owner = Owner {
    project: PROJECT,
    machine: HUB,
    session: Some(CALLER),
};

/// A pool that is never asked for a connection: the parts under test read no database.
fn idle_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test?sslmode=disable",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-worktree-lane-test".into(),
                acquire_timeout: Duration::from_millis(50),
            },
        )
        .expect("an idle pool"),
    )
}

fn git(repo: &Path, args: &[&str]) -> String {
    let args: Vec<OsString> = [
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ]
    .into_iter()
    .chain(args.iter().copied())
    .map(OsString::from)
    .collect();
    let output = run_git(repo, &args, None, Duration::from_secs(10)).expect("fixture Git runs");
    assert_eq!(output.status, GitExit::Code(0), "fixture Git {args:?}");
    String::from_utf8(output.stdout)
        .expect("fixture Git UTF-8")
        .trim()
        .to_owned()
}

/// A project root with one commit on `main` and its project metadata.
struct Repo {
    _temp: TempDir,
    home: PathBuf,
    root: PathBuf,
    head: String,
}

impl Repo {
    fn new(metadata: &str) -> Self {
        let temp = tempfile::tempdir().expect("an isolated fixture");
        let base = temp
            .path()
            .canonicalize()
            .expect("a canonical fixture root");
        let (home, root) = (base.join("home"), base.join("repo"));
        fs::create_dir_all(root.join(".gobby")).expect("project metadata folder");
        fs::create_dir(&home).expect("Gobby home");
        fs::write(root.join(".gobby/project.json"), metadata).expect("project metadata");
        git(&root, &["init", "-b", "main"]);
        git(&root, &["commit", "--allow-empty", "-m", "base"]);
        let head = git(&root, &["rev-parse", "HEAD"]);
        Self {
            _temp: temp,
            home,
            root,
            head,
        }
    }

    fn project(&self) -> CreateProject {
        CreateProject {
            repo: self.root.clone(),
            project_id: Some(PROJECT),
        }
    }

    fn registry(&self) -> PgWorktreeRegistry {
        PgWorktreeRegistry::new(idle_pool(), self.home.clone(), HUB)
    }
}

fn metadata() -> String {
    format!(r#"{{"id": "{PROJECT}", "name": "worktree-lane-fixture"}}"#)
}

fn record(id: Uuid, path: &Path, branch: &str) -> Record {
    Record {
        id,
        project_id: PROJECT,
        path: path.to_path_buf(),
        branch: branch.into(),
        base_branch: "main".into(),
    }
}

#[test]
fn a_node_delivery_gets_node_scoped_ports_with_the_registry_on() {
    let repo = Repo::new(&metadata());
    let lane = WorktreeLane::new(idle_pool(), &repo.home, HUB);
    let ports = lane.ports(None);
    assert!(matches!(ports.scope(), HookScope::Node));
    assert!(ports.registry_enabled());
}

#[test]
fn an_admitted_delivery_is_scoped_to_its_session() {
    let repo = Repo::new(&metadata());
    let lane = WorktreeLane::new(idle_pool(), &repo.home, HUB);
    let ports = lane.ports(Some((OWNER, &repo.root)));
    assert!(matches!(
        ports.scope(),
        HookScope::Local {
            session_id: Some(CALLER)
        }
    ));
}

#[test]
fn a_new_checkout_goes_under_the_repository_folder_as_python_names_it() {
    let repo = Repo::new(&metadata());
    let lane = WorktreeLane::new(idle_pool(), &repo.home, HUB);
    let ports = lane.ports(Some((OWNER, &repo.root)));
    let expected = repo.home.join("worktrees").join("repo").join("feat-x");
    assert_eq!(gobby_agents::checkout_dir_name("feat/x"), "feat-x");
    assert_eq!(ports.create_path(&repo.project(), "feat/x"), expected);
}

#[tokio::test]
async fn production_installs_no_provider_hooks_until_an_asset_source_exists() {
    let repo = Repo::new(&metadata());
    let lane = WorktreeLane::new(idle_pool(), &repo.home, HUB);
    assert_eq!(lane.hooks.provider, None, "AC-L6-1");
    let checkout = repo.root.join("checkout");
    fs::create_dir(&checkout).expect("a checkout folder");
    let ports = lane.ports(Some((OWNER, &repo.root)));
    ports
        .install_provider_hooks(&checkout)
        .await
        .expect("no provider means nothing to install");
    assert!(!checkout.join(".claude").exists());
}

#[tokio::test]
async fn the_project_comes_from_its_project_metadata_as_python_resolves_it() {
    let repo = Repo::new(&metadata());
    let registry = repo.registry();
    let nested = repo.root.join("src");
    fs::create_dir(&nested).expect("a nested folder");
    let project = registry
        .project(Some(&nested))
        .await
        .expect("a readable project");
    assert_eq!(project, Some(repo.project()));

    let missing = repo.root.join("absent");
    assert_eq!(
        registry.project(Some(&missing)).await.expect("no error"),
        None
    );

    let code_only = repo.home.join("code-only");
    fs::create_dir_all(code_only.join(".gobby")).expect("a code index root");
    fs::write(
        code_only.join(".gobby/gcode.json"),
        format!(r#"{{"id": "{PROJECT}"}}"#),
    )
    .expect("code index metadata");
    assert_eq!(
        registry.project(Some(&code_only)).await.expect("no error"),
        None,
        "Python needs project.json"
    );
}

#[tokio::test]
async fn the_base_is_the_current_branch_at_its_head() {
    let repo = Repo::new(&metadata());
    let base = repo.registry().base(&repo.project()).await.expect("a base");
    assert_eq!(
        base,
        PinnedBase {
            branch: "main".into(),
            commit: repo.head.clone(),
        }
    );
}

#[tokio::test]
async fn branch_tips_and_checkout_heads_read_the_repository() {
    let repo = Repo::new(&metadata());
    let registry = repo.registry();
    let project = repo.project();
    assert_eq!(
        registry.branch_tip(&project, "main").await.expect("a tip"),
        Some(repo.head.clone())
    );
    assert_eq!(
        registry
            .branch_tip(&project, "absent")
            .await
            .expect("no tip"),
        None
    );

    let checkout = repo.home.join("worktrees/repo/topic");
    git(
        &repo.root,
        &[
            "worktree",
            "add",
            "-b",
            "topic",
            checkout.to_str().expect("UTF-8 path"),
            "main",
        ],
    );
    let topic = record(LOCAL_ROW, &checkout, "topic");
    assert_eq!(
        registry
            .checkout_head(&project, &topic)
            .await
            .expect("a head"),
        Some(repo.head.clone())
    );
}

#[tokio::test]
async fn the_workflow_repository_prefers_the_parent_project() {
    let repo = Repo::new(&metadata());
    let registry = repo.registry();
    assert_eq!(registry.repo(&repo.root).await, Some(repo.root.clone()));

    let child = repo.home.join("child");
    fs::create_dir_all(child.join(".gobby")).expect("a child project");
    fs::write(
        child.join(".gobby/project.json"),
        format!(r#"{{"id": "{PROJECT}"}}"#),
    )
    .expect("child metadata");
    fs::write(
        child.join(".gobby/isolation.json"),
        format!(
            r#"{{"parent_project_path": "{}", "parent_project_id": "{PROJECT}"}}"#,
            repo.root.display()
        ),
    )
    .expect("child isolation marker");
    assert_eq!(registry.repo(&child).await, Some(repo.root.clone()));

    // Python drops parent fields from the tracked project.json, so the folder answers itself.
    let tracked = repo.home.join("tracked");
    fs::create_dir_all(tracked.join(".gobby")).expect("a tracked project");
    fs::write(
        tracked.join(".gobby/project.json"),
        format!(
            r#"{{"id": "{PROJECT}", "parent_project_path": "{}"}}"#,
            repo.root.display()
        ),
    )
    .expect("tracked metadata");
    assert_eq!(registry.repo(&tracked).await, Some(tracked.clone()));
    assert_eq!(registry.repo(&repo.home.join("nowhere")).await, None);
}

#[tokio::test]
async fn a_missing_registration_is_gone_only_when_its_branch_is_gone() {
    let repo = Repo::new(&metadata());
    let registry = repo.registry();
    let present = record(LOCAL_ROW, &repo.root, "main");
    assert!(
        !registry
            .registration_gone(&repo.root, &present)
            .await
            .expect("a probe")
    );

    let missing = repo.home.join("worktrees/repo/absent");
    let kept_branch = record(LOCAL_ROW, &missing, "main");
    assert!(
        !registry
            .registration_gone(&repo.root, &kept_branch)
            .await
            .expect("a probe")
    );
    let dropped_branch = record(LOCAL_ROW, &missing, "dropped");
    assert!(
        registry
            .registration_gone(&repo.root, &dropped_branch)
            .await
            .expect("a probe")
    );
}

#[tokio::test]
async fn project_metadata_is_copied_into_a_new_checkout() {
    let repo = Repo::new(&metadata());
    let checkout = repo.home.join("worktrees/repo/topic");
    git(
        &repo.root,
        &[
            "worktree",
            "add",
            "-b",
            "topic",
            checkout.to_str().expect("UTF-8 path"),
            "main",
        ],
    );
    let project = repo.project();
    let base = PinnedBase {
        branch: "main".into(),
        commit: repo.head.clone(),
    };
    let request = CreateCheckout {
        project: &project,
        name: "topic",
        path: &checkout,
        base: &base,
        mode: BranchMode::Create,
    };
    repo.registry()
        .copy_metadata(&request)
        .await
        .expect("metadata copied");
    assert!(checkout.join(".gobby/project.json").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_with_the_hub_down_is_blocked_without_naming_its_address() {
    use gobby_ingress::seams::HandlerError;

    let repo = Repo::new(&metadata());
    let lane = WorktreeLane::new(idle_pool(), &repo.home, HUB);
    let mut event = HookEvent {
        event_type: HookEventType::WorktreeCreate,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: Some(repo.root.display().to_string()),
        data: Default::default(),
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    event.data.insert("name".into(), "topic".into());
    let result = worktree_create(&mut event, &lane.ports(Some((OWNER, &repo.root)))).await;
    assert!(
        matches!(
            &result,
            Err(HandlerError::Handler { message }) if message == "Worktree registry is unavailable"
        ),
        "{result:?}"
    );
    assert!(!repo.home.join("worktrees").exists());
}

/// The failure text reaches the agent's block reason, so it may not name the hub.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_hub_is_refused_without_naming_its_address() {
    let repo = Repo::new(&metadata());
    let registry = repo.registry();
    let path = repo.home.join("worktrees/repo/topic");
    let row = record(LOCAL_ROW, &path, "topic");
    let project = repo.project();
    let base = PinnedBase {
        branch: "main".into(),
        commit: repo.head.clone(),
    };
    let request = CreateCheckout {
        project: &project,
        name: "topic",
        path: &path,
        base: &base,
        mode: BranchMode::Create,
    };
    let errors = [
        registry.acquire(OWNER, &path, None).err(),
        registry.replace(OWNER, None, &request).err(),
        registry.foreign(&path).await.err(),
        registry.record(&path).await.err(),
        registry.occupied(&path, None, None).await.err(),
        registry.delete(LOCAL_ROW).await.err(),
    ];
    for error in errors {
        assert_eq!(
            error.expect("the hub is unreachable").0,
            "Worktree registry is unavailable"
        );
    }
    let error = registry
        .clean_cargo(OWNER, &row)
        .expect_err("the hub is unreachable");
    assert_eq!(
        error.0,
        "agent_build.build_root could not be read or is invalid"
    );
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

/// Rows under `root`: this hub's checkout `a`, a foreign machine's checkout `f`, and a claimed
/// checkout `c`; sessions in `a` (the caller, at the root itself), inside `a`, a spawned seat in
/// `b` whose run ended, the claimant of `c` (no folder), a foreign machine's session in `d`, and
/// a session in `a`'s sibling `ab`.
fn seed(url: &str, root: &Path) -> anyhow::Result<()> {
    let at = |name: &str| root.join(name).display().to_string();
    let mut client = connect_readwrite_without_grant(url)?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('81f70000-0000-4000-8000-000000000003', 'worktree-lane@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('{HUB}', '81f70000-0000-4000-8000-000000000003'),
            ('{FOREIGN}', '81f70000-0000-4000-8000-000000000003');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'worktree-lane-fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, workspace_path)
         VALUES
            ('{CALLER}', 'caller', '{HUB}', 'claude', '{PROJECT}', 'active', '{a}'),
            ('{INSIDE}', 'inside', '{HUB}', 'claude', '{PROJECT}', 'active', '{a_sub}'),
            ('{ENDED_SEAT}', 'ended-seat', '{HUB}', 'claude', '{PROJECT}', 'paused', '{b}'),
            ('{CLAIMANT}', 'claimant', '{HUB}', 'claude', '{PROJECT}', 'active', NULL),
            ('{ELSEWHERE}', 'elsewhere', '{FOREIGN}', 'claude', '{PROJECT}', 'active', '{d}'),
            ('{SIBLING}', 'sibling', '{HUB}', 'claude', '{PROJECT}', 'active', '{ab}');
         INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
         VALUES ('81f70000-0000-4000-8000-000000000030', '{HUB}', '{CALLER}', '{ENDED_SEAT}',
                 'claude', 'fixture', 'completed');
         INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, base_branch, agent_session_id)
         VALUES
            ('{LOCAL_ROW}', '{PROJECT}', '{HUB}', 'feat/a', '{a}', 'main', NULL),
            ('{FOREIGN_ROW}', '{PROJECT}', '{FOREIGN}', 'feat/a', '{f}', 'main', NULL),
            ('{CLAIMED_ROW}', '{PROJECT}', '{HUB}', 'feat/c', '{c}', 'main', '{CLAIMANT}');",
        a = at("a"),
        a_sub = at("a/sub"),
        ab = at("ab"),
        b = at("b"),
        c = at("c"),
        d = at("d"),
        f = at("f"),
    ))?;
    Ok(())
}

fn hub_registry(database: &RunDatabase, home: &Path) -> anyhow::Result<PgWorktreeRegistry> {
    Ok(PgWorktreeRegistry::new(
        Arc::new(hub_pool(database)?),
        home.to_path_buf(),
        HUB,
    ))
}

/// Runs `body` on a multi-thread runtime: the registry's synchronous calls block in place.
fn on_runtime<T>(body: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(body))
}

#[test]
fn the_registry_reads_and_writes_this_hubs_rows_at_python_sql() -> anyhow::Result<()> {
    let database = database()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    seed(database.url(), &root)?;
    let a = root.join("a");
    on_runtime(async {
        let registry = hub_registry(&database, &root).expect("a registry");

        // get_by_branch and get_by_path: this machine's rows only.
        assert_eq!(
            registry
                .branch(PROJECT, "feat/a")
                .await
                .expect("branch lookup"),
            Some(record(LOCAL_ROW, &a, "feat/a"))
        );
        assert_eq!(
            registry
                .branch(PROJECT, "absent")
                .await
                .expect("branch lookup"),
            None
        );
        assert_eq!(
            registry.record(&a).await.expect("a lookup"),
            Some(record(LOCAL_ROW, &a, "feat/a"))
        );
        assert_eq!(
            registry.record(&root.join("f")).await.expect("a lookup"),
            None
        );

        // has_path_on_other_machine.
        assert!(registry.foreign(&root.join("f")).await.expect("a lookup"));
        assert!(!registry.foreign(&a).await.expect("a lookup"));

        let occupied = async |path: &str, row: Option<Uuid>, leaving: Option<Uuid>| {
            registry
                .occupied(&root.join(path), row, leaving)
                .await
                .expect("occupancy")
        };
        // A live session inside counts; the leaving session does not.
        assert!(occupied("a", Some(LOCAL_ROW), Some(CALLER)).await);
        assert!(!occupied("a/sub", None, Some(INSIDE)).await);
        // A paused spawned seat whose run ended is not live.
        assert!(!occupied("b", None, None).await);
        // The claimant counts wherever it runs, only for its own row.
        assert!(occupied("c", Some(CLAIMED_ROW), None).await);
        assert!(!occupied("c", None, None).await);
        // Another machine's session does not count.
        assert!(!occupied("d", None, None).await);
        // Sessions in `a` do not occupy its sibling `ab`; the one in `ab` does.
        assert!(occupied("ab", None, None).await);
        assert!(!occupied("ab", None, Some(SIBLING)).await);

        // acquire refuses an occupied or foreign path and admits a vacant one.
        assert!(
            registry
                .acquire(OWNER, &root.join("c"), Some(CLAIMED_ROW))
                .is_err()
        );
        assert!(registry.acquire(OWNER, &root.join("f"), None).is_err());
        assert!(registry.acquire(OWNER, &root.join("vacant"), None).is_ok());

        // delete clears every session's binding to the path and removes this hub's row.
        registry.delete(LOCAL_ROW).await.expect("a delete");
        assert_eq!(registry.record(&a).await.expect("a lookup"), None);
    })?;

    let mut client = connect_readwrite_without_grant(database.url())?;
    let caller = client.query_one(
        "SELECT workspace_path, workspace_generation FROM sessions WHERE id = $1",
        &[&CALLER],
    )?;
    assert_eq!(caller.get::<_, Option<String>>(0), None);
    assert_eq!(caller.get::<_, i32>(1), 1);
    let inside = client.query_one(
        "SELECT workspace_path, workspace_generation FROM sessions WHERE id = $1",
        &[&INSIDE],
    )?;
    assert_eq!(
        inside.get::<_, Option<String>>(0),
        Some(root.join("a/sub").display().to_string())
    );
    assert_eq!(inside.get::<_, i32>(1), 0);
    Ok(())
}

#[test]
fn replace_swaps_the_expected_row_for_python_create_fields() -> anyhow::Result<()> {
    let database = database()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    seed(database.url(), &root)?;
    let project = CreateProject {
        repo: root.join("repo"),
        project_id: Some(PROJECT),
    };
    let base = PinnedBase {
        branch: "main".into(),
        commit: "0".repeat(40),
    };
    let path = root.join("vacant");
    let request = CreateCheckout {
        project: &project,
        name: "feat/new",
        path: &path,
        base: &base,
        mode: BranchMode::Create,
    };
    let existing = record(CLAIMED_ROW, &root.join("c"), "feat/c");
    let mut setup = connect_readwrite_without_grant(database.url())?;
    setup.batch_execute("ALTER TABLE worktrees ADD COLUMN IF NOT EXISTS base_commit_sha text")?;
    setup.execute(
        "UPDATE worktrees SET base_commit_sha=$2 WHERE id=$1",
        &[&CLAIMED_ROW, &base.commit],
    )?;
    setup.execute(
        "UPDATE sessions SET workspace_path = $1 WHERE id = $2",
        &[&root.join("c").display().to_string(), &CLAIMANT],
    )?;
    drop(setup);
    let mut client = connect_readwrite_without_grant(database.url())?;
    let mut barrier = client.transaction()?;
    let key = format!("checkout-admission:{HUB}:{}", existing.path.display());
    barrier.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&key],
    )?;
    let refused = on_runtime(async {
        let registry = hub_registry(&database, &root).expect("a registry");
        Registry::replace(&registry, OWNER, Some(&existing), &request)
    })?;
    assert_eq!(
        refused.expect_err("the old path is reserved").0,
        "Checkout is busy"
    );
    barrier.rollback()?;
    assert_eq!(
        rows_at(database.url(), &existing.path)?,
        [("feat/c".into(), CLAIMED_ROW)]
    );
    assert!(rows_at(database.url(), &path)?.is_empty());
    let retained = client.query_one(
        "SELECT workspace_path, workspace_generation FROM sessions WHERE id=$1",
        &[&CLAIMANT],
    )?;
    assert_eq!(
        retained.get::<_, String>(0),
        existing.path.display().to_string()
    );
    assert_eq!(retained.get::<_, i32>(1), 0);

    let id = on_runtime(async {
        let registry = hub_registry(&database, &root).expect("a registry");
        Registry::replace(&registry, OWNER, Some(&existing), &request)
    })??;
    assert_ne!(id, CLAIMED_ROW);

    assert!(
        client
            .query_opt("SELECT 1 FROM worktrees WHERE id = $1", &[&CLAIMED_ROW])?
            .is_none()
    );
    let row = client.query_one(
        "SELECT project_id, machine_id, task_id, branch_name, worktree_path, base_branch,
                agent_session_id, status, workspace_role, last_activity_at IS NOT NULL, base_commit_sha
         FROM worktrees WHERE id = $1",
        &[&id],
    )?;
    assert_eq!(row.get::<_, Uuid>(0), PROJECT);
    assert_eq!(row.get::<_, Uuid>(1), HUB);
    assert_eq!(row.get::<_, Option<Uuid>>(2), None);
    assert_eq!(row.get::<_, String>(3), "feat/new");
    assert_eq!(row.get::<_, String>(4), path.display().to_string());
    assert_eq!(row.get::<_, String>(5), "main");
    assert_eq!(row.get::<_, Option<Uuid>>(6), None);
    assert_eq!(row.get::<_, String>(7), "active");
    assert_eq!(row.get::<_, String>(8), "task");
    assert!(row.get::<_, bool>(9));
    assert_eq!(row.get::<_, Option<String>>(10), None);
    let bound = client.query_one(
        "SELECT workspace_path, workspace_generation FROM sessions WHERE id = $1",
        &[&CLAIMANT],
    )?;
    assert_eq!(bound.get::<_, Option<String>>(0), None);
    assert_eq!(bound.get::<_, i32>(1), 1);
    Ok(())
}

const CLAIM: &str = "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
         base_branch)
     VALUES ($1, $2, $3, $4, $5, 'main')";

/// The rows at `path` on this hub, as `(branch, id)`.
fn rows_at(url: &str, path: &Path) -> anyhow::Result<Vec<(String, Uuid)>> {
    Ok(connect_readwrite_without_grant(url)?
        .query(
            "SELECT branch_name, id FROM worktrees WHERE worktree_path = $1 AND machine_id = $2",
            &[&path.display().to_string(), &HUB],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

#[test]
fn adopt_refuses_a_committed_claimant_on_23505() -> anyhow::Result<()> {
    let database = database()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    seed(database.url(), &root)?;
    let (project, base) = (
        CreateProject {
            repo: root.join("repo"),
            project_id: Some(PROJECT),
        },
        PinnedBase {
            branch: "main".into(),
            commit: "0".repeat(40),
        },
    );
    let path = root.join("vacant");
    let request = CreateCheckout {
        project: &project,
        name: "feat/new",
        path: &path,
        base: &base,
        mode: BranchMode::Reuse,
    };
    // A competitor committed the branch at another path first: only idx_worktrees_branch
    // stands between it and the adoption.
    let competitor = Uuid::new_v4();
    connect_readwrite_without_grant(database.url())?.execute(
        CLAIM,
        &[
            &competitor,
            &PROJECT,
            &HUB,
            &"feat/new",
            &root.join("competitor").display().to_string(),
        ],
    )?;

    let refused = on_runtime(async {
        let registry = hub_registry(&database, &root).expect("a registry");
        Registry::adopt(&registry, OWNER, &request)
    })?;
    assert_eq!(
        refused.expect_err("the claimant's branch refuses").0,
        "Checkout or branch is already registered"
    );
    assert!(rows_at(database.url(), &path)?.is_empty());
    assert_eq!(
        rows_at(database.url(), &root.join("competitor"))?,
        [("feat/new".to_owned(), competitor)]
    );
    Ok(())
}

#[test]
fn adopt_refuses_a_path_claim_arriving_after_its_checks_on_23505() -> anyhow::Result<()> {
    let database = database()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    seed(database.url(), &root)?;
    let (project, base) = (
        CreateProject {
            repo: root.join("repo"),
            project_id: Some(PROJECT),
        },
        PinnedBase {
            branch: "main".into(),
            commit: "0".repeat(40),
        },
    );
    let path = root.join("vacant");
    let request = CreateCheckout {
        project: &project,
        name: "feat/new",
        path: &path,
        base: &base,
        mode: BranchMode::Reuse,
    };
    // Another branch's row claims the same path after adoption's own checks passed: the
    // trigger writes it inside adoption's transaction, just before adoption's insert, so only
    // idx_worktrees_path stands between them.
    connect_readwrite_without_grant(database.url())?.batch_execute(
        "CREATE FUNCTION fixture_claim_path() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.branch_name = 'feat/new' THEN
                 INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                        base_branch)
                 VALUES (gen_random_uuid(), NEW.project_id, NEW.machine_id, 'other/claim',
                         NEW.worktree_path, 'main');
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER fixture_claim_path BEFORE INSERT ON worktrees
             FOR EACH ROW EXECUTE FUNCTION fixture_claim_path();",
    )?;

    let refused = on_runtime(async {
        let registry = hub_registry(&database, &root).expect("a registry");
        Registry::adopt(&registry, OWNER, &request)
    })?;
    assert_eq!(
        refused.expect_err("the path claim refuses").0,
        "Checkout or branch is already registered"
    );
    // The refused transaction rolled back whole: neither row stays.
    assert!(rows_at(database.url(), &path)?.is_empty());
    Ok(())
}

/// A pin with the real pin's replace semantics: `gcode pin` replaces the overlay's pin rows
/// with the checkout's current selection (crates/gcode/src/commands/pin.rs:40-44), as one
/// DELETE and one INSERT per table (`replace_pins`, pin.rs:256 and :281-290). Each pin here
/// replaces the checkout's one pin state with its current HEAD and counts the call.
#[derive(Default)]
struct ReplacingPin {
    calls: std::sync::Mutex<usize>,
    state: std::sync::Mutex<std::collections::BTreeMap<PathBuf, String>>,
}

impl CheckoutPin for ReplacingPin {
    fn pin<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<()>> {
        *self.calls.lock().expect("the pin count") += 1;
        let head = git(path, &["rev-parse", "HEAD"]);
        self.state
            .lock()
            .expect("the pin state")
            .insert(path.to_path_buf(), head);
        Box::pin(async { Ok(()) })
    }
}

/// A hub-backed lane whose first, keyed run created `feat/x` and committed its row.
struct Witnessed {
    database: RunDatabase,
    repo: Repo,
    lane: WorktreeLane,
    project: CreateProject,
    base: PinnedBase,
    path: PathBuf,
    id: Uuid,
}

impl Witnessed {
    fn new() -> anyhow::Result<Self> {
        let database = database()?;
        let repo = Repo::new(&metadata());
        seed(database.url(), repo.home.parent().expect("a fixture root"))?;
        let lane = WorktreeLane::new(Arc::new(hub_pool(&database)?), &repo.home, HUB);
        let project = repo.project();
        let base = PinnedBase {
            branch: "main".into(),
            commit: repo.head.clone(),
        };
        let path = lane
            .ports(Some((OWNER, &repo.root)))
            .create_path(&project, "feat/x");
        let mut witnessed = Self {
            database,
            repo,
            lane,
            project,
            base,
            path,
            id: Uuid::nil(),
        };
        witnessed.id = on_runtime(async {
            let ports = witnessed.lane.ports(Some((OWNER, &witnessed.repo.root)));
            let request = witnessed.request();
            let first = witnessed.recovery(false);
            ports
                .create_witnessed_checkout(&request, Some(&first))
                .await
                .expect("a witnessed checkout");
            let id = ports
                .create_record(&request, PROJECT)
                .await
                .expect("its row");
            ports
                .record_witness(&request, &first, WitnessUpdate::Done(Stage::Row))
                .await;
            id
        })?;
        Ok(witnessed)
    }

    fn request(&self) -> CreateCheckout<'_> {
        CreateCheckout {
            project: &self.project,
            name: "feat/x",
            path: &self.path,
            base: &self.base,
            mode: BranchMode::Create,
        }
    }

    fn recovery(&self, detached_replay: bool) -> Recovery<'_> {
        self.lane
            .recovery(Some("fixture-key"), detached_replay)
            .expect("a keyed delivery")
    }

    fn record(&self) -> Record {
        Record {
            id: self.id,
            project_id: PROJECT,
            path: self.path.clone(),
            branch: "feat/x".into(),
            base_branch: "main".into(),
        }
    }

    /// The stages of each witness in the lane's witness folder.
    fn witness_stages(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let mut stages = Vec::new();
        for entry in fs::read_dir(&self.lane.witnesses)? {
            let witness: serde_json::Value = serde_json::from_slice(&fs::read(entry?.path())?)?;
            stages.push(witness["stages"].clone());
        }
        Ok(stages)
    }
}

fn hub_pool(database: &RunDatabase) -> anyhow::Result<Pool> {
    Ok(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-worktree-lane-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

#[test]
fn dormant_checkout_cut_keeps_existing_hook_removal() -> anyhow::Result<()> {
    let witnessed = Witnessed::new()?;
    let record = witnessed.record();
    let ports = witnessed.lane.ports(Some((OWNER, &witnessed.repo.root)));
    let mut client = connect_readwrite_without_grant(witnessed.database.url())?;
    let mut barrier = client.transaction()?;
    let key = format!("checkout-admission:{HUB}:{}", record.path.display());
    barrier.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&key],
    )?;
    on_runtime(worktree_remove(&mut remove_event(&witnessed), &ports))??;
    barrier.rollback()?;
    assert!(!record.path.exists());
    assert!(git(&witnessed.repo.root, &["branch", "--list", "feat/x"]).is_empty());
    assert!(rows_at(witnessed.database.url(), &record.path)?.is_empty());
    Ok(())
}

#[test]
fn enabled_checkout_cut_uses_admission_without_legacy_fallback() -> anyhow::Result<()> {
    use gobby_core::write_fence::WriteFence;

    let witnessed = Witnessed::new()?;
    let mut client = connect_readwrite_without_grant(witnessed.database.url())?;
    let source = witnessed.repo.root.to_str().expect("fixture source");
    client.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&HUB, &PROJECT, &source],
    )?;
    client.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('hook-removal-fixture', 1, 'fixture-signing-placeholder')",
        &[],
    )?;
    let pool = Arc::new(
        hub_pool(&witnessed.database)?.with_fence(WriteFence::new("hook-removal-fixture", 1)),
    );
    let registry = PgWorktreeRegistry::new(Arc::clone(&pool), witnessed.repo.home.clone(), HUB)
        .with_checkout_admission();
    let ports = NativeWorktrees {
        scope: Some(LocalScope {
            owner: OWNER,
            repository: &witnessed.repo.root,
            checkout_root: &witnessed.lane.root,
        }),
        registry_enabled: true,
        registry: &registry,
        hooks: &witnessed.lane.hooks,
        index: &witnessed.lane.pin,
    };
    let record = witnessed.record();
    on_runtime(async {
        let mut blocker = pool.get().await?;
        let barrier = blocker.transaction().await?;
        let key = format!("checkout-admission:{HUB}:{}", record.path.display());
        barrier
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&key],
            )
            .await?;
        worktree_remove(&mut remove_event(&witnessed), &ports).await?;
        assert!(record.path.is_dir());
        barrier.rollback().await?;
        worktree_remove(&mut remove_event(&witnessed), &ports).await?;
        Ok::<_, anyhow::Error>(())
    })??;
    assert!(!record.path.exists());
    assert!(rows_at(witnessed.database.url(), &record.path)?.is_empty());
    Ok(())
}

fn remove_event(witnessed: &Witnessed) -> HookEvent {
    let mut event = HookEvent {
        event_type: HookEventType::WorktreeRemove,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: Some(witnessed.repo.root.display().to_string()),
        data: Default::default(),
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    event.data.insert(
        "worktree_path".into(),
        witnessed.path.display().to_string().into(),
    );
    event
}

/// Plan §7: under the checkout lock, a continuation re-reads the row at its path and stops,
/// marking and running nothing, when another writer replaced it.
#[test]
fn a_continuation_stops_when_its_row_was_replaced_before_the_lock() -> anyhow::Result<()> {
    let witnessed = Witnessed::new()?;
    let found = witnessed.record();
    let mut client = connect_readwrite_without_grant(witnessed.database.url())?;
    client.execute("DELETE FROM worktrees WHERE id = $1", &[&witnessed.id])?;
    let replacement = Uuid::new_v4();
    client.execute(
        CLAIM,
        &[
            &replacement,
            &PROJECT,
            &HUB,
            &"feat/x",
            &witnessed.path.display().to_string(),
        ],
    )?;

    let outcome = on_runtime(async {
        let ports = witnessed.lane.ports(Some((OWNER, &witnessed.repo.root)));
        ports
            .continue_registered(&witnessed.request(), &found, &witnessed.recovery(true))
            .await
    })?;

    assert!(matches!(outcome, Recovered::Refused), "{outcome:?}");
    assert_eq!(
        witnessed.witness_stages()?,
        [serde_json::json!({"row": true, "setup": false, "pin": false})],
        "nothing was marked"
    );
    assert!(
        !witnessed.path.join(".gobby/project.json").exists(),
        "setup did not run"
    );
    assert_eq!(
        rows_at(witnessed.database.url(), &witnessed.path)?,
        [("feat/x".to_owned(), replacement)]
    );
    Ok(())
}

/// Item 13 and the accepted pin deviation: a continuation whose pin flag was lost after the pin
/// ran pins once more under stable inputs, leaving the same single pin state and no pending pin,
/// and a later replay finds nothing left to run.
#[test]
fn a_lost_pin_flag_re_pins_once_and_leaves_no_pending_pin() -> anyhow::Result<()> {
    let witnessed = Witnessed::new()?;
    let pins = ReplacingPin::default();
    let ports = NativeWorktrees {
        scope: Some(LocalScope {
            owner: OWNER,
            repository: &witnessed.repo.root,
            checkout_root: &witnessed.lane.root,
        }),
        registry_enabled: true,
        registry: &witnessed.lane.registry,
        hooks: &witnessed.lane.hooks,
        index: &pins,
    };
    let (request, record) = (witnessed.request(), witnessed.record());
    let replay = witnessed.recovery(true);

    let (first_pin, completed, again) = on_runtime(async {
        // The first run's setup and pin both ran; the reply and the pin flag were lost.
        ports
            .copy_project_metadata(&request)
            .await
            .expect("setup ran");
        ports
            .record_witness(&request, &replay, WitnessUpdate::Done(Stage::Setup))
            .await;
        ports.pin_index(&witnessed.path).await.expect("pin ran");
        let first_pin = pins.state.lock().expect("the pin state").clone();
        let completed = ports.continue_registered(&request, &record, &replay).await;
        let again = ports.continue_registered(&request, &record, &replay).await;
        (first_pin, completed, again)
    })?;

    assert!(matches!(completed, Recovered::Completed), "{completed:?}");
    assert!(matches!(again, Recovered::Unwitnessed), "{again:?}");
    assert_eq!(*pins.calls.lock().expect("the pin count"), 2, "one re-pin");
    let pinned = pins.state.lock().expect("the pin state").clone();
    assert_eq!(
        pinned,
        std::collections::BTreeMap::from([(witnessed.path.clone(), witnessed.repo.head.clone())]),
        "one pin state, at the checkout's commit"
    );
    assert_eq!(pinned, first_pin, "the re-pin left the first pin's state");
    assert!(
        witnessed.witness_stages()?.is_empty(),
        "no pending pin stays"
    );
    assert_eq!(
        rows_at(witnessed.database.url(), &witnessed.path)?,
        [("feat/x".to_owned(), witnessed.id)]
    );
    Ok(())
}
