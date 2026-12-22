use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::reload::{ReloadReport, apply_reload, plan_reload, registered_checkouts};
use gobby_pipelines::store::PipelineStore;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use tokio::runtime::Runtime;
use uuid::Uuid;

const LOCAL: Uuid = Uuid::from_u128(0x7081_0000_0000_4000_8000_0000_0000_0001);
const REMOTE: Uuid = Uuid::from_u128(0x7081_0000_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0x7081_0000_0000_4000_8000_0000_0000_0003);
const FOREIGN: Uuid = Uuid::from_u128(0x7081_0000_0000_4000_8000_0000_0000_0004);
const DELETED: Uuid = Uuid::from_u128(0x7081_0000_0000_4000_8000_0000_0000_0005);
const GLOBAL: Uuid = Uuid::from_u128(2);

const FILES: [(&str, &str); 4] = [
    (
        "agents/a.yml",
        "type: agent\nname: reload-agent\nworkflows:\n  rule_selectors: {}\nprompts:\n  agent: Fixture prompt\n",
    ),
    (
        "pipelines/p.yml",
        "type: pipeline\nname: reload-pipeline\nsteps:\n  - id: sample\n    exec: echo sample\n",
    ),
    (
        "rules/r.yml",
        "group: fixture-group\nrules:\n  reload-rule:\n    event: before_tool\n    effect:\n      type: block\n      reason: Fixture reason\n",
    ),
    (
        "variables/v.yml",
        "type: variable\nname: reload-variable\nvalue: fixture\n",
    ),
];

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("workflow-reload-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "user.email=reload@example.test",
            "-c",
            "user.name=Reload fixture",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn with_database(test: impl FnOnce(&mut Client, Pool, &Runtime)) {
    let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).unwrap();
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut db = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut db, "public")?.apply()?;
            Ok(())
        },
    )
    .unwrap();
    let mut db = connect_readwrite_without_grant(database.url()).unwrap();
    db.batch_execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('70810000-0000-4000-8000-000000000006', 'reload@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
         ('70810000-0000-4000-8000-000000000001', 'reload-local', '70810000-0000-4000-8000-000000000006'),
         ('70810000-0000-4000-8000-000000000002', 'reload-remote', '70810000-0000-4000-8000-000000000006');
         INSERT INTO projects (id, name, deleted_at) VALUES
         ('70810000-0000-4000-8000-000000000003', 'reload-local', NULL),
         ('70810000-0000-4000-8000-000000000004', 'reload-remote', NULL),
         ('70810000-0000-4000-8000-000000000005', 'reload-deleted', NOW());",
    )
    .unwrap();
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-workflow-reload-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    test(&mut db, pool, &runtime);
}

fn register(db: &mut Client, machine: Uuid, project: Uuid, root: &Path) {
    db.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&machine, &project, &root.to_str().unwrap()],
    )
    .unwrap();
}

#[test]
fn selects_only_registered_local_live_project_checkouts() {
    let scratch = Scratch::new();
    with_database(|db, pool, runtime| {
        for (machine, project) in [
            (LOCAL, PROJECT),
            (REMOTE, FOREIGN),
            (LOCAL, DELETED),
            (LOCAL, GLOBAL),
        ] {
            register(db, machine, project, &scratch.0.join(project.to_string()));
        }
        let select = |project| {
            runtime
                .block_on(registered_checkouts(&pool, LOCAL, project))
                .unwrap()
                .into_iter()
                .map(|row| row.project_id())
                .collect::<Vec<_>>()
        };
        assert_eq!(select(None), [PROJECT]);
        assert_eq!(select(Some(PROJECT)), [PROJECT]);
        assert!(select(Some(FOREIGN)).is_empty());
    });
}

#[test]
fn reloads_the_main_checkout_and_defers_retirement_until_every_kind_succeeds() {
    let main = Scratch::new();
    let scratch = Scratch::new();
    let linked = scratch.0.join("linked");
    let home = scratch.0.join("home");
    fs::create_dir(&home).unwrap();
    git(&main.0, &["init", "-q"]);
    git(&main.0, &["commit", "-qm", "fixture", "--allow-empty"]);
    git(
        &main.0,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    let workflows = main.0.join(".gobby/workflows");
    for (path, body) in FILES {
        write(&workflows, path, body);
    }
    write(
        &linked.join(".gobby/workflows"),
        "pipelines/overlay.yml",
        &FILES[1].1.replace("reload-pipeline", "overlay-pipeline"),
    );
    write(
        &home,
        "workflows/pipelines/global.yml",
        &FILES[1].1.replace("reload-pipeline", "reload-global"),
    );

    with_database(|db, pool, runtime| {
        register(db, LOCAL, PROJECT, &linked);
        let checkouts = runtime
            .block_on(registered_checkouts(&pool, LOCAL, Some(PROJECT)))
            .unwrap();
        let store = PipelineStore::new(pool);
        let reload = || -> ReloadReport {
            let plan = plan_reload(&home, &checkouts);
            runtime.block_on(apply_reload(&store, &plan)).unwrap()
        };
        let initial = reload();
        assert_eq!(initial.synced, 5);
        assert_eq!(initial.orphaned, 0);
        assert!(initial.errors.is_empty());
        let live_names = |db: &mut Client| -> Vec<String> {
            db.query(
                "SELECT name FROM agent_definitions WHERE project_id = $1 AND deleted_at IS NULL
                 UNION ALL
                 SELECT name FROM pipeline_definitions WHERE project_id = $1 AND deleted_at IS NULL
                 UNION ALL
                 SELECT name FROM rule_definitions WHERE project_id = $1 AND deleted_at IS NULL
                 UNION ALL
                 SELECT name FROM session_variable_defaults WHERE project_id = $1 AND deleted_at IS NULL
                 ORDER BY name",
                &[&PROJECT],
            )
            .unwrap()
            .into_iter()
            .map(|row| row.get(0))
            .collect()
        };
        assert_eq!(
            live_names(db),
            [
                "reload-agent",
                "reload-pipeline",
                "reload-rule",
                "reload-variable",
            ]
        );
        db.execute(
            "INSERT INTO pipeline_definitions (id, name, project_id, definition_json, tags)
             VALUES (gen_random_uuid(), 'retained-bundle', $1, '{}', '[\"gobby\"]')",
            &[&PROJECT],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_variable_defaults (id, name, project_id, source)
             VALUES (gen_random_uuid(), 'retained-db-only', $1, 'installed')",
            &[&PROJECT],
        )
        .unwrap();
        let existing = [
            "reload-agent",
            "reload-pipeline",
            "reload-rule",
            "reload-variable",
            "retained-bundle",
            "retained-db-only",
        ];
        assert_eq!(live_names(db), existing);
        for (path, _) in FILES {
            fs::remove_file(workflows.join(path)).unwrap();
        }
        fs::remove_file(home.join("workflows/pipelines/global.yml")).unwrap();
        write(
            &workflows,
            "rules/rejected.yml",
            "group: fixture-group\nrules:\n  invalid-rule:\n    event: before_tool\n    priority: invalid\n",
        );
        let rejected = reload();
        assert_eq!(rejected.orphaned, 0);
        assert_eq!(rejected.errors.len(), 1);
        assert_eq!(live_names(db), existing);

        fs::remove_file(workflows.join("rules/rejected.yml")).unwrap();
        write(&workflows, "rules/malformed.yml", "rules: [");
        let incomplete = reload();
        assert_eq!(incomplete.orphaned, 0);
        assert_eq!(incomplete.errors.len(), 1);
        assert_eq!(live_names(db), existing);

        fs::remove_file(workflows.join("rules/malformed.yml")).unwrap();
        let pointer = fs::read_to_string(linked.join(".git")).unwrap();
        let backlink = linked
            .join(pointer.trim().strip_prefix("gitdir: ").unwrap())
            .join("gitdir");
        let original_backlink = fs::read(&backlink).unwrap();
        fs::write(&backlink, main.0.join(".git").to_str().unwrap()).unwrap();
        assert_eq!(reload().orphaned, 0);
        assert_eq!(live_names(db), existing);
        fs::write(backlink, original_backlink).unwrap();

        let config = main.0.join(".gobby");
        let offline = main.0.join(".gobby-offline");
        fs::rename(&config, &offline).unwrap();
        assert_eq!(reload().orphaned, 0);
        assert_eq!(live_names(db), existing);
        fs::rename(offline, config).unwrap();

        let complete = reload();
        assert_eq!(complete.orphaned, 4);
        assert!(complete.errors.is_empty());
        assert_eq!(live_names(db), ["retained-bundle", "retained-db-only"]);
        assert_eq!(reload().orphaned, 0);
        let global_live: bool = db
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM pipeline_definitions
                    WHERE project_id IS NULL AND name = 'reload-global' AND deleted_at IS NULL
                )",
                &[],
            )
            .unwrap()
            .get(0);
        assert!(global_live);

        #[cfg(unix)]
        {
            let marker = linked.join(".git");
            fs::remove_file(&marker).unwrap();
            std::os::unix::fs::symlink(main.0.join(".git"), marker).unwrap();
            let directory_link = reload();
            assert_eq!(directory_link.synced, 1);
            assert!(directory_link.errors.is_empty());
            assert_eq!(
                live_names(db),
                ["overlay-pipeline", "retained-bundle", "retained-db-only"]
            );
        }
    });
}

fn reload_project(home: &Path, pool: &Arc<Pool>, runtime: &Runtime) -> ReloadReport {
    let checkouts = runtime
        .block_on(registered_checkouts(pool, LOCAL, Some(PROJECT)))
        .unwrap();
    let store = PipelineStore::from_shared_pool(Arc::clone(pool));
    runtime
        .block_on(apply_reload(&store, &plan_reload(home, &checkouts)))
        .unwrap()
}

/// Python's `_mark_project_import` tags every project-imported kind, pipelines included.
#[test]
fn a_project_pipeline_import_carries_the_project_import_tag() {
    let main = Scratch::new();
    let home = main.0.join("home");
    fs::create_dir(&home).unwrap();
    write(
        &main.0.join(".gobby/workflows"),
        "pipelines/p.yml",
        &FILES[1]
            .1
            .replace("reload-pipeline", "tagged-pipeline")
            .replace("type: pipeline\n", "type: pipeline\ntags: [fixture]\n"),
    );

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &main.0);
        let tags = |db: &mut Client| -> Vec<String> {
            db.query_one(
                "SELECT ARRAY(SELECT jsonb_array_elements_text(tags)) FROM pipeline_definitions
                 WHERE project_id = $1 AND name = 'tagged-pipeline' AND deleted_at IS NULL",
                &[&PROJECT],
            )
            .unwrap()
            .get(0)
        };
        for _ in 0..2 {
            let report = reload_project(&home, &pool, runtime);
            assert_eq!(report.synced, 1);
            assert!(report.errors.is_empty());
            assert_eq!(tags(db), ["fixture", "project-workflow-import"]);
        }
    });
}

/// Python skips a kind path that is not a directory, so the scan stays complete.
#[test]
fn a_kind_path_that_is_a_file_is_skipped_and_retirement_proceeds() {
    let main = Scratch::new();
    let home = main.0.join("home");
    fs::create_dir(&home).unwrap();
    let workflows = main.0.join(".gobby/workflows");
    write(&workflows, "pipelines/p.yml", FILES[1].1);
    write(
        &workflows,
        "pipelines/retired.yml",
        &FILES[1].1.replace("reload-pipeline", "retired-pipeline"),
    );

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &main.0);
        assert_eq!(reload_project(&home, &pool, runtime).synced, 2);
        fs::remove_file(workflows.join("pipelines/retired.yml")).unwrap();
        fs::write(workflows.join("rules"), "not a directory").unwrap();

        let report = reload_project(&home, &pool, runtime);

        assert!(report.errors.is_empty());
        assert_eq!(report.synced, 1);
        assert_eq!(report.orphaned, 1);
        let live: Vec<String> = db
            .query(
                "SELECT name FROM pipeline_definitions
                 WHERE project_id = $1 AND deleted_at IS NULL ORDER BY name",
                &[&PROJECT],
            )
            .unwrap()
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(live, ["reload-pipeline"]);
    });
}

/// Python skips a dangling YAML link. Native matches when the link's target lies lexically
/// inside the checkout; a target outside it keeps the scan incomplete (ruling a0019f10).
#[cfg(unix)]
#[test]
fn a_dangling_yaml_link_inside_the_checkout_is_skipped_and_retirement_proceeds() {
    use std::os::unix::fs::symlink;

    let main = Scratch::new();
    let outside = Scratch::new();
    let home = main.0.join("home");
    fs::create_dir(&home).unwrap();
    let workflows = main.0.join(".gobby/workflows");
    let retired = || FILES[1].1.replace("reload-pipeline", "retired-pipeline");
    write(&workflows, "pipelines/p.yml", FILES[1].1);
    write(&workflows, "pipelines/retired.yml", &retired());

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &main.0);
        assert_eq!(reload_project(&home, &pool, runtime).synced, 2);
        fs::remove_file(workflows.join("pipelines/retired.yml")).unwrap();
        symlink("missing.yml", workflows.join("pipelines/inside.yml")).unwrap();

        let inside = reload_project(&home, &pool, runtime);

        assert!(inside.errors.is_empty());
        assert_eq!(inside.synced, 1);
        assert_eq!(inside.orphaned, 1);

        write(&workflows, "pipelines/retired.yml", &retired());
        assert_eq!(reload_project(&home, &pool, runtime).synced, 2);
        fs::remove_file(workflows.join("pipelines/retired.yml")).unwrap();
        fs::remove_file(workflows.join("pipelines/inside.yml")).unwrap();
        symlink(
            outside.0.join("missing.yml"),
            workflows.join("pipelines/outside.yml"),
        )
        .unwrap();

        let escaping = reload_project(&home, &pool, runtime);

        assert_eq!(escaping.errors.len(), 1);
        assert_eq!(escaping.orphaned, 0);
    });
}

#[cfg(windows)]
fn register_replacement(db: &mut Client, root: &Path) {
    let updated = db
        .execute(
            "UPDATE project_checkouts SET root_path = $3 WHERE machine_id = $1 AND project_id = $2",
            &[&LOCAL, &PROJECT, &root.to_str().unwrap()],
        )
        .unwrap();
    assert_eq!(updated, 1);
}

#[cfg(windows)]
fn live_pipelines(db: &mut Client) -> Vec<String> {
    db.query(
        "SELECT name FROM pipeline_definitions WHERE project_id = $1 AND deleted_at IS NULL
         ORDER BY name",
        &[&PROJECT],
    )
    .unwrap()
    .into_iter()
    .map(|row| row.get(0))
    .collect()
}

#[cfg(windows)]
fn write_pipeline(checkout: &Path, name: &str) {
    write(
        &checkout.join(".gobby/workflows"),
        FILES[1].0,
        &FILES[1].1.replace("reload-pipeline", name),
    );
}

#[cfg(windows)]
fn init_checkout(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["commit", "-qm", "fixture", "--allow-empty"]);
}

#[cfg(windows)]
fn add_linked_checkout(root: &Path, linked: &Path) {
    git(
        root,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
}

#[cfg(windows)]
#[test]
fn windows_reload_admits_ordinary_and_linked_checkouts() {
    let main = Scratch::new();
    let scratch = Scratch::new();
    let linked = scratch.0.join("linked");
    let home = scratch.0.join("home");
    fs::create_dir(&home).unwrap();
    init_checkout(&main.0);
    add_linked_checkout(&main.0, &linked);
    write_pipeline(&main.0, "ordinary-pipeline");
    write_pipeline(&linked, "linked-overlay");

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &main.0);
        let ordinary = reload_project(&home, &pool, runtime);
        assert_eq!(ordinary.synced, 1);
        assert!(ordinary.errors.is_empty());
        assert_eq!(live_pipelines(db), ["ordinary-pipeline"]);

        register_replacement(db, &linked);
        write_pipeline(&main.0, "primary-pipeline");
        let redirected = reload_project(&home, &pool, runtime);
        assert_eq!(redirected.synced, 1);
        assert_eq!(redirected.orphaned, 1);
        assert!(redirected.errors.is_empty());
        assert_eq!(live_pipelines(db), ["primary-pipeline"]);
    });
}

#[cfg(windows)]
#[test]
fn windows_reload_refuses_unverified_checkout_selection() {
    use gobby_core::files_home::{ReadOnlyFilesHome, RelPath};

    let main = Scratch::new();
    let scratch = Scratch::new();
    let linked = scratch.0.join("linked");
    let alternate = scratch.0.join("alternate");
    let junction = scratch.0.join("junction");
    let home = scratch.0.join("home");
    fs::create_dir(&home).unwrap();
    init_checkout(&main.0);
    add_linked_checkout(&main.0, &linked);
    add_linked_checkout(&main.0, &alternate);
    write_pipeline(&main.0, "retained-pipeline");

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &main.0);
        assert_eq!(reload_project(&home, &pool, runtime).synced, 1);
        assert_eq!(live_pipelines(db), ["retained-pipeline"]);
        write_pipeline(&main.0, "unverified-primary");
        write_pipeline(&linked, "unverified-origin");
        write_pipeline(&alternate, "unverified-alternate");

        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&main.0)
            .status()
            .expect("run junction fixture command");
        assert!(status.success(), "create junction fixture");
        register_replacement(db, &junction);
        let reparse = reload_project(&home, &pool, runtime);
        fs::remove_dir(&junction).unwrap();
        assert_eq!(reparse.synced, 0);
        assert_eq!(reparse.orphaned, 0);
        assert_eq!(live_pipelines(db), ["retained-pipeline"]);

        let pointer = fs::read_to_string(linked.join(".git")).unwrap();
        let backlink = linked
            .join(pointer.trim().strip_prefix("gitdir: ").unwrap())
            .join("gitdir");
        let alternate_marker = alternate.join(".git");
        let marker = RelPath::new(".git").unwrap();
        let marker_identity = |root: &Path| {
            ReadOnlyFilesHome::hold_readable(root)
                .unwrap()
                .open_read(&marker)
                .unwrap()
                .identity()
        };
        assert_ne!(marker_identity(&linked), marker_identity(&alternate));
        fs::write(backlink, alternate_marker.to_str().unwrap()).unwrap();
        register_replacement(db, &linked);
        let mismatched = reload_project(&home, &pool, runtime);
        assert_eq!(mismatched.synced, 0);
        assert_eq!(mismatched.orphaned, 0);
        assert_eq!(live_pipelines(db), ["retained-pipeline"]);
    });
}

#[cfg(windows)]
#[test]
fn windows_reload_refuses_new_nearer_git_marker() {
    let main = Scratch::new();
    let child = main.0.join("registered-child");
    let home = main.0.join("home");
    fs::create_dir(&child).unwrap();
    fs::create_dir(&home).unwrap();
    init_checkout(&main.0);
    write_pipeline(&child, "seeded-pipeline");

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &child);
        assert_eq!(reload_project(&home, &pool, runtime).synced, 1);
        assert_eq!(live_pipelines(db), ["seeded-pipeline"]);

        write_pipeline(&child, "stale-inventory");
        let checkouts = runtime
            .block_on(registered_checkouts(&pool, LOCAL, Some(PROJECT)))
            .unwrap();
        let plan = plan_reload(&home, &checkouts);
        fs::create_dir(child.join(".git")).unwrap();
        let store = PipelineStore::from_shared_pool(pool);
        let report = runtime.block_on(apply_reload(&store, &plan)).unwrap();
        assert_eq!(report.synced, 0);
        assert_eq!(report.orphaned, 0);
        assert_eq!(live_pipelines(db), ["seeded-pipeline"]);
    });
}

#[cfg(windows)]
#[test]
fn windows_reload_rechecks_checkout_between_retirements() {
    let main = Scratch::new();
    let child = main.0.join("registered-child");
    let home = main.0.join("home");
    fs::create_dir(&child).unwrap();
    fs::create_dir(&home).unwrap();
    init_checkout(&main.0);
    let workflows = child.join(".gobby/workflows");
    for (path, body) in FILES {
        write(&workflows, path, body);
    }

    with_database(|db, pool, runtime| {
        let pool = Arc::new(pool);
        register(db, LOCAL, PROJECT, &child);
        assert_eq!(reload_project(&home, &pool, runtime).synced, 4);
        for (path, _) in FILES {
            fs::remove_file(workflows.join(path)).unwrap();
        }
        let checkouts = runtime
            .block_on(registered_checkouts(&pool, LOCAL, Some(PROJECT)))
            .unwrap();
        let plan = plan_reload(&home, &checkouts);
        let store = PipelineStore::from_shared_pool(pool);

        let report = std::thread::scope(|threads| {
            let mut barrier = db.transaction().unwrap();
            barrier
                .batch_execute("LOCK TABLE agent_definitions IN ACCESS EXCLUSIVE MODE")
                .unwrap();
            let applying = threads.spawn(|| runtime.block_on(apply_reload(&store, &plan)));
            // Wait for the first retirement to reach PostgreSQL with its checkout
            // check already complete, then add the nearer marker before it finishes.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let waiting: bool = barrier
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks
                             WHERE locktype = 'relation' AND NOT granted
                               AND relation = 'agent_definitions'::regclass
                               AND database = (SELECT oid FROM pg_database
                                               WHERE datname = current_database())
                         )",
                        &[],
                    )
                    .unwrap()
                    .get(0);
                if waiting {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "agent retirement never reached the lock"
                );
            }
            fs::create_dir(child.join(".git")).unwrap();
            barrier.commit().unwrap();
            applying.join().unwrap().unwrap()
        });
        assert_eq!(report.synced, 0);
        assert_eq!(report.orphaned, 1);
        assert!(report.errors.is_empty());
        let live_names: Vec<String> = db
            .query(
                "SELECT name FROM agent_definitions WHERE project_id = $1 AND deleted_at IS NULL
                 UNION ALL
                 SELECT name FROM pipeline_definitions WHERE project_id = $1 AND deleted_at IS NULL
                 UNION ALL
                 SELECT name FROM rule_definitions WHERE project_id = $1 AND deleted_at IS NULL
                 UNION ALL
                 SELECT name FROM session_variable_defaults WHERE project_id = $1 AND deleted_at IS NULL
                 ORDER BY name",
                &[&PROJECT],
            )
            .unwrap()
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(
            live_names,
            ["reload-pipeline", "reload-rule", "reload-variable"]
        );
    });
}
