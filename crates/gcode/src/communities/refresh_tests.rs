use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::{CodeVectorSettings, Context, ProjectIndexScope};
use crate::index::api::{self, IndexWriteMode};
use crate::index::indexer::{IndexDegradation, IndexOutcome, refresh_communities};
use crate::models::{ImportRelation, IndexedFile};
use crate::{db, models};

use super::{
    LabelSource, StoredCommunity, read_for_context, refresh_project_communities,
    refresh_with_partition_builder,
};

#[path = "serial_db_persistence_tests.rs"]
mod serial_db_persistence_tests;

#[path = "sibling_read_tests.rs"]
mod sibling_read_tests;

#[test]
#[serial_test::serial(serial_db)]
fn standalone_transactions_keep_the_session_isolation() {
    let (mut conn, _, _, _cleanup) = seeded_project("standalone-isolation");
    conn.batch_execute("SET default_transaction_isolation = 'repeatable read'")
        .expect("set the standalone caller's session default");
    let fence = community_test_fence(&mut conn);
    let lease = db::IndexLease::new(fence, || true);

    let mut standalone = db::transaction(&mut conn, None).expect("standalone index transaction");
    let isolation: String = standalone
        .query_one("SHOW transaction_isolation", &[])
        .expect("read standalone isolation")
        .get(0);
    assert_eq!(isolation, "repeatable read");
    standalone.rollback().expect("end standalone transaction");

    let mut leased = db::transaction(&mut conn, Some(&lease)).expect("leased index transaction");
    let isolation: String = leased
        .query_one("SHOW transaction_isolation", &[])
        .expect("read leased isolation")
        .get(0);
    assert_eq!(isolation, "read committed");
}

#[test]
#[serial_test::serial(serial_db)]
fn leased_refresh_preserves_a_newer_partition() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("leased-refresh-newer");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &project_id, &root, "pkg/b.py", &["pkg.a"]);
    let mut newer = db::connect_readwrite(&database_url).expect("newer writer");
    let mut ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    let fence = community_test_fence(&mut conn);
    ctx.index_lease = Some(db::IndexLease::new(fence, || true));
    newer
        .batch_execute("SET lock_timeout = '1s'")
        .expect("bound the newer write");

    let refresh = refresh_with_partition_builder(&mut conn, &ctx, |identity, rows| {
        let mut replacement = db::begin_community_refresh(&mut newer, &ctx.machine_id, &project_id)
            .expect("newer writer can lock the state while the old partition builds");
        replacement
            .load_prior()
            .expect("load newer writer's prior rows");
        replacement
            .commit_with_input_digest(
                vec![stored_row(
                    &project_id,
                    90,
                    &["pkg/a.py", "pkg/b.py"],
                    "0000000000000090",
                )],
                90,
                "newer",
                Some("newer-inputs"),
            )
            .expect("commit newer partition");
        super::partition::build_partition(identity, rows)
    });

    assert!(refresh.is_err(), "an obsolete partition must be retried");
    let state = db::begin_community_refresh(&mut conn, &ctx.machine_id, &project_id)
        .expect("read the surviving partition");
    assert_eq!(state.watermark(), 90);
    assert_eq!(state.partition_signature(), Some("newer"));
    assert_eq!(state.input_digest(), Some("newer-inputs"));
    state.skip().expect("release observer state lock");
    let rows = raw_rows(&mut conn, &project_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].community_id, 90);
    assert_eq!(rows[0].member_signature, "0000000000000090");
}

#[test]
#[serial_test::serial(serial_db)]
fn stopped_lease_during_partition_build_refuses_refresh() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let (mut conn, database_url, project_id, _cleanup) = seeded_project("leased-refresh-stop");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &project_id, &root, "pkg/b.py", &["pkg.a"]);
    let mut observer = db::connect_readwrite(&database_url).expect("fence observer");
    let mut ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    let active = Arc::new(AtomicBool::new(true));
    let worker_active = Arc::clone(&active);
    let fence = community_test_fence(&mut conn);
    let key = fence.key();
    ctx.index_lease = Some(db::IndexLease::new(fence, move || {
        worker_active.load(Ordering::Acquire)
    }));

    let refresh = refresh_with_partition_builder(&mut conn, &ctx, |identity, rows| {
        let free: bool = observer
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&key])
            .expect("check the successor fence")
            .get(0);
        assert!(free, "partition building must not hold the fence");
        active.store(false, Ordering::Release);
        super::partition::build_partition(identity, rows)
    });

    let error = refresh.expect_err("the stopped lease must refuse the partition commit");
    assert!(error.to_string().contains("lost lease"), "{error:#}");
    let state = db::begin_community_refresh(&mut conn, &ctx.machine_id, &project_id)
        .expect("read the unchanged partition");
    assert_eq!(state.partition_signature(), None);
    assert_eq!(state.input_digest(), None);
    state.skip().expect("release observer state lock");
    assert!(raw_rows(&mut conn, &project_id).is_empty());
}

fn community_test_fence(conn: &mut postgres::Client) -> gobby_core::write_fence::WriteFence {
    let identity = "c004488b859e493a";
    conn.batch_execute(
        "CREATE TEMP TABLE deployment_runtime (deployment_token text, fencing_epoch bigint)",
    )
    .expect("isolate deployment state");
    conn.execute(
        "INSERT INTO deployment_runtime VALUES ($1, 1)",
        &[&identity],
    )
    .expect("arm the lease");
    gobby_core::write_fence::WriteFence::new(identity, 1)
}

#[test]
#[serial_test::serial(serial_db)]
fn input_digest_skips_partition_build_and_rebuilds_changed_imports() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("input-digest");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &project_id, &root, "pkg/b.py", &["pkg.a"]);
    seed_file(&mut conn, &project_id, &root, "pkg/c.py", &[]);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    let mut builds = 0;
    let mut refresh = |conn: &mut postgres::Client| {
        refresh_with_partition_builder(conn, &ctx, |identity, rows| {
            builds += 1;
            super::partition::build_partition(identity, rows)
        })
        .expect("counted refresh")
    };

    let first = refresh(&mut conn);
    let before = raw_rows(&mut conn, &project_id);
    let unchanged = refresh(&mut conn);
    assert!(unchanged.skipped_unchanged);
    assert_eq!(unchanged.communities, first.communities);
    assert_eq!(raw_rows(&mut conn, &project_id), before);

    replace_imports(
        &mut conn,
        &project_id,
        "pkg/a.py",
        &["pkg.b".to_owned(), "pkg.c".to_owned()],
    );
    let changed = refresh(&mut conn);
    assert!(!changed.skipped_unchanged);
    assert!(refresh(&mut conn).skipped_unchanged);
    assert_eq!(
        builds, 2,
        "unchanged inputs must never invoke partition building"
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn input_digest_tracks_visible_files_and_refreshes_after_migration() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("digest-files");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &[]);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &ctx).expect("initial refresh");
    let before = raw_rows(&mut conn, &project_id);
    let id = db::id_param(&project_id).expect("project uuid");
    conn.execute(
        "UPDATE code_indexed_project_states SET community_input_digest = NULL WHERE project_id = $1",
        &[&id],
    )
    .expect("simulate migrated project");
    let mut builds = 0;
    let mut refresh = |conn: &mut postgres::Client| {
        refresh_with_partition_builder(conn, &ctx, |identity, rows| {
            builds += 1;
            super::partition::build_partition(identity, rows)
        })
        .expect("counted refresh")
    };
    assert!(refresh(&mut conn).skipped_unchanged);
    assert!(refresh(&mut conn).skipped_unchanged);
    assert_eq!(raw_rows(&mut conn, &project_id), before);
    seed_file(&mut conn, &project_id, &root, "pkg/isolated.py", &[]);
    let changed = refresh(&mut conn);
    assert!(!changed.skipped_unchanged);
    assert_eq!(changed.communities, 2);
    assert!(refresh(&mut conn).skipped_unchanged);
    assert_eq!(
        builds, 2,
        "NULL digest rebuilds once; isolated files invalidate it"
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn input_digest_deduplicates_and_sorts_import_rows() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("digest-dedup");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(
        &mut conn,
        &project_id,
        &root,
        "pkg/a.py",
        &["pkg.b", "external"],
    );
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    let mut inputs = super::identity::load_project_inputs(&mut conn, &ctx).expect("inputs");
    let before = inputs.digest(&ctx);
    inputs.rows.extend(inputs.rows.clone());
    inputs.rows.reverse();
    assert_eq!(inputs.digest(&ctx), before);
    inputs
        .rows
        .push(("pkg/a.py".to_owned(), "new_module".to_owned()));
    assert_ne!(inputs.digest(&ctx), before);
}

#[test]
#[serial_test::serial(serial_db, serial_env)]
fn managed_worktree_refresh_updates_offsets_and_denies_foreign_overlay() {
    use crate::config::ServiceConfigSelection;
    use crate::freshness::{FreshnessScope, FreshnessStatus, ensure_fresh};
    use crate::index::api::{IndexOptions, IndexRequest};
    use gobby_core::grant::{DirectConnections, managed_direct_grant, write_managed_bootstrap};

    let (mut owner, database_url, parent_id, _parent_cleanup) = seeded_project("managed-offsets");
    let tmp = tempfile::tempdir().expect("temporary workspace");
    let tmp_root = tmp.path().canonicalize().expect("canonical temp root");
    let parent_root = tmp_root.join("parent");
    let admitted_root = tmp_root.join("admitted");
    let foreign_root = tmp_root.join("foreign");
    let rel = "src/lib.rs";
    for root in [&parent_root, &admitted_root, &foreign_root] {
        fs::create_dir_all(root.join("src")).expect("create source directory");
        fs::create_dir_all(root.join(".gobby")).expect("create identity directory");
        fs::write(root.join(rel), "pub fn located() {}\n").expect("write source");
        fs::write(
            root.join(".gobby/project.json"),
            serde_json::json!({"id": parent_id}).to_string(),
        )
        .expect("write project identity");
        if root != &parent_root {
            fs::write(
                root.join(".gobby/isolation.json"),
                serde_json::json!({
                    "parent_project_id": parent_id,
                    "parent_project_path": parent_root,
                })
                .to_string(),
            )
            .expect("write overlay marker");
        }
    }
    // TMPDIR can live inside the lane's linked worktree. Give the fixture
    // parent its own Git boundary so resolution cannot inherit that worktree.
    let parent_git = std::process::Command::new("git")
        .current_dir(&parent_root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "init",
            "--quiet",
            "--template=",
        ])
        .arg("--separate-git-dir")
        .arg(tmp_root.join("parent-gitdir"))
        .output()
        .expect("initialize fixture parent repository");
    assert!(
        parent_git.status.success(),
        "{}",
        String::from_utf8_lossy(&parent_git.stderr)
    );
    let admitted_id = crate::project::code_index_id_for_root(&admitted_root);
    let foreign_id = crate::project::code_index_id_for_root(&foreign_root);
    let _admitted_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: admitted_id.clone(),
    };
    let mut managed = managed_overlay_principal(
        &mut owner,
        &database_url,
        &parent_id,
        &parent_root,
        &admitted_root,
        db::id_param(&admitted_id).expect("admitted overlay UUID"),
    );
    let mut parent_ctx = test_context(database_url, &parent_id, ProjectIndexScope::Single);
    parent_ctx.project_root = parent_root.clone();
    api::index_files(
        IndexRequest {
            project_root: parent_root.clone(),
            path_filter: None,
            explicit_files: vec![PathBuf::from(rel)],
            full: true,
            require_cpp_semantics: false,
            sync_projections: false,
        },
        &parent_ctx,
        IndexOptions::default(),
    )
    .expect("index parent under owner before managed reads");

    let home = tmp_root.join("home");
    fs::create_dir_all(&home).expect("create isolated home");
    fs::write(home.join("machine_id"), managed.machine_id.to_string())
        .expect("write fixture machine identity");
    let mut grant = managed_direct_grant(
        &parent_id,
        &managed.machine_id.to_string(),
        &DirectConnections::postgres(&managed.managed_database_url),
    );
    grant.principal.kind = gobby_core::grant::PrincipalKind::ToolChat;
    grant.principal.execution_id = Some(managed.execution_id.to_string());
    grant.principal.session_id = Some(managed.session_id.to_string());
    // Production managed bundles omit overlays; only the DB binding carries it.
    assert!(grant.principal.code_overlay_project_id.is_none());
    let grant = grant.with_checksum();
    let bootstrap = write_managed_bootstrap(&home, &grant).expect("write fixture grant");
    // Keep a temporary local endpoint bound but non-serving so grant acquisition
    // cannot reach the user's daemon, including inherited daemon URL overrides.
    let daemon = std::net::TcpListener::bind("127.0.0.1:0").expect("isolated endpoint");
    let daemon_url = format!("http://{}", daemon.local_addr().expect("endpoint address"));
    let owner_database_url = parent_ctx.database_url.clone();
    temp_env::with_vars(
        [
            ("GOBBY_HOME", Some(home.as_os_str())),
            (
                gobby_core::grant::MANAGED_BOOTSTRAP_ENV,
                Some(bootstrap.as_os_str()),
            ),
            ("GOBBY_DAEMON_URL", Some(std::ffi::OsStr::new(&daemon_url))),
            ("GOBBY_AGENT_RUN_ID", None),
            ("GOBBY_MANAGED_EXECUTION_ID", None),
            ("GOBBY_AGENT_API_TOKEN", None),
            ("GCODE_FRESHNESS_INFLIGHT", None),
        ],
        || {
            let resolve = |root: &Path| {
                Context::resolve_with_services(
                    Some(root.to_str().expect("UTF-8 root")),
                    true,
                    ServiceConfigSelection::database_only(),
                )
            };
            // A foreign overlay is denied even before the admitted overlay has
            // index metadata; the frozen UUID remains an actionable diagnostic.
            let error = resolve(&foreign_root).expect_err("deny unindexed foreign overlay");
            let typed = error
                .downcast_ref::<crate::cli_error::CliError>()
                .expect("typed denial");
            assert_eq!(typed.code, "code_overlay_mismatch");
            assert!(typed.message.contains(&admitted_id));
            assert!(
                typed
                    .message
                    .contains(foreign_root.to_str().expect("foreign root"))
            );
            assert_eq!(crate::dispatch::classify_run_error(&error).exit, 2);

            let mut parent_ctx = resolve(&parent_root).expect("parent remains readable");
            parent_ctx.quiet = false;
            let parent_symbols =
                crate::visibility::visible_symbols_for_file(managed.client(), &parent_ctx, rel)
                    .expect("read parent through managed role");
            assert_eq!(parent_symbols.len(), 1);
            assert_eq!(parent_symbols[0].name, "located");
            assert_eq!(parent_symbols[0].line_start, 1);

            // Parent reads are admitted, but only the overlay is writable. A stale
            // parent must not attempt an RLS-denied refresh, and must say that its
            // rows no longer describe the worktree.
            fs::write(
                parent_root.join(rel),
                "// stale parent\npub fn located() {}\n",
            )
            .expect("change parent source outside managed write scope");
            assert!(
                !parent_ctx
                    .can_refresh_index()
                    .expect("parent write authority")
            );
            crate::test_env::clear_captured_logs();
            let stale = FreshnessStatus::Stale(vec![rel.to_string()]);
            assert_eq!(
                ensure_fresh(&parent_ctx, FreshnessScope::Files(vec![PathBuf::from(rel)]))
                    .expect("read-only parent freshness skips writes"),
                stale
            );
            assert_eq!(
                ensure_fresh(&parent_ctx, FreshnessScope::Project)
                    .expect("read-only project freshness skips writes"),
                stale
            );
            crate::dispatch::ensure_project_fresh(&parent_ctx, false)
                .expect("read-only parent dispatch skips writes");
            assert!(
                crate::test_env::captured_logs(log::Level::Warn)
                    .iter()
                    .any(|line| line.contains("gcode index is stale for 1 path(s)"))
            );
            fs::write(parent_root.join(rel), "pub fn located() {}\n")
                .expect("restore parent source");

            let mut ctx = resolve(&admitted_root).expect("resolve admitted managed overlay");
            ctx.quiet = false;
            // This synthetic overlay can be beneath an ignored scratch path.
            // Index its explicit fixture files independently of outer ignore rules.
            ctx.indexing.respect_gitignore = false;
            assert!(ctx.can_refresh_index().expect("overlay write authority"));
            // A writable, unindexed overlay must warn when its refresh lock is
            // held. This positive control proves the absence checks can observe
            // warnings from the same dispatch path.
            let mut holder =
                db::connect_readwrite(&owner_database_url).expect("connect refresh lock holder");
            let lock_key = crate::index_lock::project_lock_key(&ctx.project_id);
            holder
                .execute("SELECT pg_advisory_lock($1)", &[&lock_key])
                .expect("hold overlay refresh lock");
            crate::test_env::clear_captured_logs();
            crate::dispatch::ensure_project_fresh(&ctx, false)
                .expect("busy overlay dispatch serves existing index");
            assert!(
                crate::test_env::captured_logs(log::Level::Warn)
                    .iter()
                    .any(|line| line.contains("gcode index refresh already running")),
                "busy writable overlay must emit a captured refresh warning"
            );
            drop(holder);
            let mut context_connection =
                db::connect_readonly(&ctx.database_url).expect("connect from managed context");
            let context_role: String = context_connection
                .query_one("SELECT session_user::text", &[])
                .expect("inspect context login")
                .get(0);
            assert_eq!(context_role, managed.role_name);
            drop(context_connection);
            let refresh = || {
                ensure_fresh(&ctx, FreshnessScope::Files(vec![PathBuf::from(rel)]))
                    .expect("managed refresh")
            };
            assert_eq!(refresh(), FreshnessStatus::Checked);
            let symbols = crate::visibility::visible_symbols_for_file(managed.client(), &ctx, rel)
                .expect("read admitted symbols");
            assert_eq!(symbols.len(), 1);
            assert_eq!(symbols[0].name, "located");
            assert_eq!(symbols[0].line_start, 1);
            assert_eq!(symbols[0].byte_start, 0);

            fs::write(admitted_root.join(rel), "// moved\n\npub fn located() {}\n")
                .expect("move function in admitted overlay");
            assert_eq!(refresh(), FreshnessStatus::Checked);
            let symbols = crate::visibility::visible_symbols_for_file(managed.client(), &ctx, rel)
                .expect("read refreshed symbols");
            assert_eq!(symbols.len(), 1);
            assert_eq!(symbols[0].name, "located");
            assert_eq!(symbols[0].line_start, 3);
            assert_eq!(symbols[0].byte_start, 10);

            let error = resolve(&foreign_root).expect_err("deny foreign overlay before freshness");
            let typed = error
                .downcast_ref::<crate::cli_error::CliError>()
                .expect("typed denial");
            assert_eq!(typed.code, "code_overlay_mismatch");
            assert_eq!(typed.exit_status, 2);
            assert!(
                typed
                    .message
                    .contains(admitted_root.to_str().expect("admitted root"))
            );
            assert!(
                typed
                    .message
                    .contains(foreign_root.to_str().expect("foreign root"))
            );
            assert!(
                typed
                    .recovery
                    .as_deref()
                    .is_some_and(|text| text.contains("grant issued for the requested workspace"))
            );
            assert!(!typed.message.contains("serving existing index"));
            let index_error = crate::commands::index::run(
                &ctx,
                &admitted_root,
                Some(foreign_root.to_str().expect("foreign root").to_string()),
                None,
                false,
                false,
                false,
                false,
                None,
                crate::output::Format::Json,
            )
            .expect_err("index positional foreign path is denied");
            assert_eq!(
                index_error
                    .downcast_ref::<crate::cli_error::CliError>()
                    .expect("typed index denial")
                    .code,
                "code_overlay_mismatch"
            );
            let original_cwd = std::env::current_dir().expect("original working directory");
            std::env::set_current_dir(&admitted_root).expect("managed caller working directory");
            let id_result = Context::resolve_for_project_id_with_services(
                &foreign_id,
                true,
                ServiceConfigSelection::database_only(),
            );
            let admitted_id_result = Context::resolve_for_project_id_with_services(
                &admitted_id,
                true,
                ServiceConfigSelection::database_only(),
            );
            std::env::set_current_dir(original_cwd).expect("restore working directory");
            admitted_id_result.expect("project-ID commands admit own overlay");
            let id_error = id_result.expect_err("project-ID commands deny foreign scope");
            assert_eq!(
                id_error
                    .downcast_ref::<crate::cli_error::CliError>()
                    .expect("typed project-ID denial")
                    .code,
                "code_overlay_mismatch",
                "{id_error:#}"
            );
            let foreign_count: i64 = owner
                .query_one(
                    "SELECT count(*) FROM code_indexed_projects WHERE id = $1",
                    &[&db::id_param(&foreign_id).expect("foreign overlay UUID")],
                )
                .expect("foreign overlay remains untouched")
                .get(0);
            assert_eq!(foreign_count, 0);

            // The already-issued read-only login gains reads from live registration.
            // Its frozen admitted overlay remains its only write scope.
            let writer_id = uuid::Uuid::new_v4();
            let reader_run_id = uuid::Uuid::new_v4();
            let task_id = uuid::Uuid::new_v4();
            let sibling_worktree_id = uuid::Uuid::new_v4();
            let parent_uuid = db::id_param(&parent_id).expect("parent UUID");
            let _assignment_cleanup = ReaderAssignmentCleanup {
                database_url: owner_database_url.clone(),
                reader_id: managed.session_id,
                writer_id,
                task_id,
                run_id: reader_run_id,
                worktree_id: sibling_worktree_id,
            };
            owner.execute(
                "INSERT INTO sessions(id, external_id, machine_id, source, project_id, workspace_path)
                 VALUES ($1, $2, $3, 'test', $4, $5)",
                &[&writer_id, &writer_id.to_string(), &managed.machine_id,
                    &parent_uuid, &foreign_root.to_string_lossy().as_ref()],
            ).expect("seed current task claimant");
            owner
                .execute(
                    "INSERT INTO agent_runs(id, parent_session_id, child_session_id, machine_id,
                     provider, prompt, agent_name, status)
                 VALUES ($1, $2, $2, $3, 'codex', 'reader fixture', 'synthetic-reader', 'running')",
                    &[&reader_run_id, &managed.session_id, &managed.machine_id],
                )
                .expect("bind existing session to agent run");
            owner
                .execute(
                    "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                    &[&reader_run_id, &managed.session_id],
                )
                .expect("bind agent run");
            owner.execute(
                "INSERT INTO tasks(id, project_id, title, claimed_by_session_id, validation_criteria)
                 VALUES ($1, $2, 'managed reader evidence', $3, 'Bound evidence remains read-only.')",
                &[&task_id, &parent_uuid, &writer_id],
            ).expect("seed claimed task");
            owner
                .execute(
                    "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path)
                 VALUES ($1, $2, $3, $4, $5)",
                    &[
                        &sibling_worktree_id,
                        &parent_uuid,
                        &managed.machine_id,
                        &sibling_worktree_id.to_string(),
                        &foreign_root.to_string_lossy().as_ref(),
                    ],
                )
                .expect("register sibling worktree");
            owner.execute(
                "INSERT INTO session_tasks(session_id, task_id, action) VALUES ($1, $2, 'reviewing')",
                &[&managed.session_id, &task_id],
            ).expect("start task assignment");

            let git = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .current_dir(&foreign_root)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args([
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                    ])
                    .args(args)
                    .output()
                    .expect("run isolated git");
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8(output.stdout)
                    .expect("Git output")
                    .trim()
                    .to_string()
            };
            let foreign_git_dir = tmp_root.join("foreign-gitdir");
            git(&[
                "init",
                "--quiet",
                "--template=",
                "--separate-git-dir",
                foreign_git_dir
                    .to_str()
                    .expect("foreign fixture Git directory"),
            ]);
            git(&["add", rel]);
            git(&["commit", "--quiet", "-m", "reader fixture"]);
            let mut writer_ctx = test_context(
                owner_database_url.clone(),
                &foreign_id,
                ProjectIndexScope::Overlay {
                    overlay_project_id: foreign_id.clone(),
                    overlay_root: foreign_root.clone(),
                    parent_project_id: parent_id.clone(),
                    parent_root: parent_root.clone(),
                },
            );
            writer_ctx.project_root = foreign_root.clone();
            let _sibling_cleanup = ProjectCleanup {
                database_url: owner_database_url.clone(),
                project_id: foreign_id.clone(),
            };
            api::index_files(
                IndexRequest {
                    project_root: foreign_root.clone(),
                    path_filter: None,
                    explicit_files: vec![PathBuf::from(rel)],
                    full: true,
                    require_cpp_semantics: false,
                    sync_projections: false,
                },
                &writer_ctx,
                IndexOptions::default(),
            )
            .expect("writer indexes committed candidate");
            let mut reader_ctx =
                resolve(&foreign_root).expect("registered sibling admits read-only evidence");
            reader_ctx.quiet = false;
            assert!(
                !reader_ctx
                    .can_refresh_index()
                    .expect("read-only write authority")
            );
            let request = serde_json::json!({
                "schema_version": 1, "operation": "read",
                "binding": {"project_id": foreign_id,
                    "commit_oid": git(&["rev-parse", "HEAD"]),
                    "tree_oid": git(&["rev-parse", "HEAD^{tree}"])},
                "read": {"kind": "range", "path": rel, "start_line": 1, "end_line": 1}
            });
            let prepared = crate::commands::evidence::preflight(
                &request.to_string(),
                crate::output::Format::Json,
                false,
                Some(foreign_root.to_str().expect("sibling root")),
            )
            .expect("prepare commit-bound evidence");
            crate::test_env::clear_captured_logs();
            crate::commands::evidence::run(&reader_ctx, prepared, false)
                .expect("second reader reads bound evidence");
            fs::write(
                foreign_root.join(rel),
                "// stale read\npub fn located() {}\n",
            )
            .expect("stale read-only checkout");
            assert_eq!(
                ensure_fresh(&reader_ctx, FreshnessScope::Project)
                    .expect("read-only context skips refresh"),
                FreshnessStatus::Stale(vec![rel.to_string()])
            );
            crate::dispatch::ensure_project_fresh(&reader_ctx, false)
                .expect("read-only dispatch skips writes");
            assert!(
                crate::test_env::captured_logs(log::Level::Warn)
                    .iter()
                    .any(|line| line.contains("gcode index is stale for 1 path(s)"))
            );
            let write_error = crate::commands::index::run(
                &reader_ctx,
                &foreign_root,
                None,
                None,
                true,
                false,
                false,
                false,
                None,
                crate::output::Format::Json,
            )
            .expect_err("assigned read-only session cannot run index writes");
            assert!(
                format!("{write_error:#}").contains("row-level security"),
                "unexpected write denial: {write_error:#}"
            );
            owner
                .execute("DELETE FROM session_tasks WHERE task_id = $1", &[&task_id])
                .expect("end task assignment");
            resolve(&foreign_root).expect("registered sibling remains readable without assignment");
            owner
                .execute(
                    "UPDATE worktrees SET status = 'removed' WHERE id = $1",
                    &[&sibling_worktree_id],
                )
                .expect("retire sibling worktree");
            resolve(&foreign_root).expect_err("inactive sibling worktree is refused again");
        },
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn refresh_writes_rows_watermark_and_signature() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("refresh-writes");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &project_id, &root, "pkg/b.py", &["pkg.a"]);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);

    let report = refresh_project_communities(&mut conn, &ctx).expect("refresh communities");

    assert_eq!(report.communities, 1);
    assert_eq!(report.new_ids, 1);
    assert!(!report.skipped_unchanged);
    let state = project_state(&mut conn, &project_id);
    assert_eq!(state.0, 1);
    assert!(state.1.is_some());
    let rows = raw_rows(&mut conn, &project_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].members, vec!["pkg/a.py", "pkg/b.py"]);
    assert_eq!(rows[0].representatives, vec!["pkg/a.py", "pkg/b.py"]);
}

#[test]
#[serial_test::serial(serial_db)]
fn unchanged_partition_skips_write() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("skip-write");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &project_id, &root, "pkg/b.py", &["pkg.a"]);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &ctx).expect("first refresh");
    let before = raw_rows(&mut conn, &project_id)[0].refreshed_at;

    let report = refresh_project_communities(&mut conn, &ctx).expect("second refresh");

    assert!(report.skipped_unchanged);
    assert_eq!(report.changed, 0);
    assert_eq!(raw_rows(&mut conn, &project_id)[0].refreshed_at, before);
}

#[test]
#[serial_test::serial(serial_db)]
fn stale_label_version_recomputes_unchanged_partition() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("label-version");
    let root = Path::new("/tmp").join(&project_id);
    seed_file(&mut conn, &project_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &project_id, &root, "pkg/b.py", &["pkg.a"]);
    seed_file(&mut conn, &project_id, &root, "pkg/c.py", &["pkg.d"]);
    seed_file(&mut conn, &project_id, &root, "pkg/d.py", &["pkg.c"]);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &ctx).expect("first refresh");
    // Rewind to what a binary before the label version wrote: colliding bare
    // labels under an unversioned partition signature.
    let stored = project_state(&mut conn, &project_id)
        .1
        .expect("stored signature");
    let unversioned = stored
        .split_once(':')
        .map_or(stored.as_str(), |(_, bare)| bare);
    let id = db::id_param(&project_id).expect("project uuid");
    conn.execute(
        "UPDATE code_communities SET label = 'pkg', label_deterministic = 'pkg'
         WHERE project_id = $1",
        &[&id],
    )
    .expect("rewind labels");
    conn.execute(
        "UPDATE code_indexed_project_states SET partition_signature = $2
         WHERE project_id = $1",
        &[&id, &unversioned],
    )
    .expect("rewind signature");

    let report = refresh_project_communities(&mut conn, &ctx).expect("stale-version refresh");

    assert!(!report.skipped_unchanged);
    assert_eq!(
        (report.new_ids, report.retired_ids, report.changed),
        (0, 0, 1)
    );
    let labels = raw_rows(&mut conn, &project_id)
        .into_iter()
        .map(|row| (row.label, row.label_deterministic))
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            ("pkg".to_owned(), "pkg".to_owned()),
            ("pkg #2".to_owned(), "pkg #2".to_owned()),
        ]
    );
    let again = refresh_project_communities(&mut conn, &ctx).expect("third refresh");
    assert!(again.skipped_unchanged);
}

#[test]
#[serial_test::serial(serial_db)]
fn refresh_failure_degrades_index_outcome() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("degraded");
    let mut ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    ctx.project_id = "not-a-uuid".to_string();
    let mut outcome = IndexOutcome::default();

    refresh_communities(&mut conn, &ctx, &mut outcome);

    assert!(outcome.communities.is_none());
    assert!(matches!(
        outcome.degraded.as_slice(),
        [IndexDegradation::CommunityRefreshFailed { message }]
            if message.contains("invalid uuid id")
    ));
}

#[test]
#[serial_test::serial(serial_db)]
fn read_for_context_prefers_overlay_rows() {
    let (mut conn, database_url, parent_id, _parent_cleanup) = seeded_project("read-parent");
    let (_, _, overlay_id, _overlay_cleanup) = seeded_project("read-overlay");
    store_partition(
        &mut conn,
        &parent_id,
        vec![stored_row(
            &parent_id,
            4,
            &["parent.py"],
            "1111111111111111",
        )],
        4,
        "parent",
    );
    store_partition(
        &mut conn,
        &overlay_id,
        vec![stored_row(
            &overlay_id,
            9,
            &["overlay.py"],
            "2222222222222222",
        )],
        9,
        "overlay",
    );
    let ctx = overlay_context(database_url, &parent_id, &overlay_id);

    let overlay = read_for_context(&mut conn, &ctx).expect("read overlay rows");
    assert_eq!(overlay[0].project_id, overlay_id);
    assert_eq!(overlay[0].community_id, 9);

    conn.execute(
        "DELETE FROM code_communities WHERE project_id = $1",
        &[&db::id_param(&overlay_id).expect("overlay id")],
    )
    .expect("delete overlay rows");
    conn.execute(
        "UPDATE code_indexed_project_states SET partition_signature = NULL WHERE project_id = $1",
        &[&db::id_param(&overlay_id).expect("overlay id")],
    )
    .expect("reset overlay signature");
    let fallback = read_for_context(&mut conn, &ctx).expect("read parent fallback");
    assert_eq!(fallback[0].project_id, parent_id);
    assert_eq!(fallback[0].community_id, 4);
}

#[test]
#[serial_test::serial(serial_db)]
fn replace_is_atomic_under_concurrent_read() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("atomic-read");
    store_partition(
        &mut conn,
        &project_id,
        vec![stored_row(&project_id, 1, &["old.py"], "1111111111111111")],
        1,
        "old",
    );
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let replace = db::begin_replace(&mut conn, &machine_id, &project_id).expect("begin replace");
    let (sender, receiver) = mpsc::channel();
    let reader_url = database_url.clone();
    let reader_project = project_id.clone();
    let reader = thread::spawn(move || {
        let mut reader = db::connect_readwrite(&reader_url).expect("reader connection");
        sender
            .send(raw_rows(&mut reader, &reader_project))
            .expect("send visible rows");
    });
    let visible = receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("reader is not blocked by uncommitted replacement");
    assert_eq!(visible[0].members, vec!["old.py"]);
    replace
        .commit(
            vec![stored_row(&project_id, 1, &["new.py"], "2222222222222222")],
            1,
            "new",
        )
        .expect("commit replacement");
    reader.join().expect("reader thread");
    assert_eq!(raw_rows(&mut conn, &project_id)[0].members, vec!["new.py"]);
}

#[test]
#[serial_test::serial(serial_db)]
fn label_written_during_refresh_is_not_lost() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("label-race");
    store_partition(
        &mut conn,
        &project_id,
        vec![stored_row(&project_id, 1, &["old.py"], "1111111111111111")],
        1,
        "old",
    );
    let project_uuid = db::id_param(&project_id).expect("project id");
    conn.execute(
        "UPDATE code_communities
         SET label = 'model-before', label_source = 'model', label_confidence = 0.8,
             label_model = 'labeler-v1', labeled_signature = member_signature
         WHERE project_id = $1 AND community_id = 1",
        &[&project_uuid],
    )
    .expect("commit model label before refresh lock");
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let replace = db::begin_replace(&mut conn, &machine_id, &project_id).expect("begin replace");
    assert_eq!(replace.prior()[0].label, "model-before");

    let (started_sender, started_receiver) = mpsc::channel();
    let (done_sender, done_receiver) = mpsc::channel();
    let writer_url = database_url.clone();
    let writer_project = project_id.clone();
    let writer = thread::spawn(move || {
        let mut writer = db::connect_readwrite(&writer_url).expect("writer connection");
        started_sender.send(()).expect("signal update start");
        let updated = writer
            .execute(
                "UPDATE code_communities
                 SET label = 'model-late', label_source = 'model', label_confidence = 0.9,
                     label_model = 'labeler-v2', labeled_signature = member_signature
                 WHERE project_id = $1 AND community_id = 1
                   AND member_signature = '1111111111111111'",
                &[&db::id_param(&writer_project).expect("writer project id")],
            )
            .expect("guarded label update");
        done_sender.send(updated).expect("send update count");
    });
    started_receiver.recv().expect("writer started");
    assert!(
        done_receiver
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    let mut replacement = replace.prior()[0].clone();
    replacement.members = vec!["new.py".to_string()];
    replacement.member_signature = "2222222222222222".to_string();
    replacement.refreshed_at = SystemTime::now();
    replace
        .commit(vec![replacement], 1, "new")
        .expect("commit replacement");
    assert_eq!(
        done_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("late update completes"),
        0
    );
    writer.join().expect("writer thread");
    let stored = raw_rows(&mut conn, &project_id);
    assert_eq!(stored[0].label, "model-before");
    assert_ne!(
        stored[0].labeled_signature.as_deref(),
        Some(stored[0].member_signature.as_str())
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn overlay_refresh_seeds_prior_rows_from_parent() {
    let (mut conn, database_url, parent_id, _parent_cleanup) = seeded_project("seed-parent");
    let (_, _, overlay_id, _overlay_cleanup) = seeded_project("seed-overlay");
    let root = Path::new("/tmp").join(&parent_id);
    seed_file(&mut conn, &parent_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &parent_id, &root, "pkg/b.py", &["pkg.a"]);
    pin_parent_files(
        &mut conn,
        &parent_id,
        &overlay_id,
        &["pkg/a.py", "pkg/b.py"],
    );
    let parent_ctx = test_context(database_url.clone(), &parent_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &parent_ctx).expect("refresh parent");
    let parent_uuid = db::id_param(&parent_id).expect("parent id");
    conn.execute(
        "UPDATE code_communities
         SET label = 'parent model', label_source = 'model', label_confidence = 0.93,
             label_model = 'labeler-v1', labeled_signature = member_signature
         WHERE project_id = $1",
        &[&parent_uuid],
    )
    .expect("seed parent model label");
    conn.execute(
        "UPDATE code_indexed_project_states
         SET community_id_watermark = 40
         WHERE project_id = $1",
        &[&parent_uuid],
    )
    .expect("raise parent watermark");
    let ctx = overlay_context(database_url, &parent_id, &overlay_id);

    let report = refresh_project_communities(&mut conn, &ctx).expect("refresh overlay");

    assert!(!report.skipped_unchanged);
    let rows = raw_rows(&mut conn, &overlay_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].community_id, 1);
    assert_eq!(rows[0].label, "parent model");
    assert_eq!(rows[0].label_source, LabelSource::Model);
    assert_eq!(project_state(&mut conn, &overlay_id).0, 40);
}

#[test]
#[serial_test::serial(serial_db)]
fn overlay_refresh_seeds_parent_rows_as_managed_principal() {
    let (mut owner, database_url, parent_id, _parent_cleanup) = seeded_project("managed-parent");
    let parent_root = Path::new("/tmp").join(&parent_id);
    seed_file(&mut owner, &parent_id, &parent_root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut owner, &parent_id, &parent_root, "pkg/b.py", &["pkg.a"]);
    let parent_ctx = test_context(database_url.clone(), &parent_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut owner, &parent_ctx).expect("refresh parent");
    let parent_uuid = db::id_param(&parent_id).expect("parent id");
    owner
        .execute(
            "UPDATE code_communities
             SET label = 'parent model', label_source = 'model', label_confidence = 0.93,
                 label_model = 'labeler-v1', labeled_signature = member_signature
             WHERE project_id = $1",
            &[&parent_uuid],
        )
        .expect("seed parent model label");
    owner
        .execute(
            "UPDATE code_indexed_project_states
             SET community_id_watermark = 40
             WHERE project_id = $1",
            &[&parent_uuid],
        )
        .expect("raise parent watermark");

    let overlay_root = Path::new("/tmp").join(format!("managed-overlay-{parent_id}"));
    let overlay_root_text = overlay_root.to_string_lossy().into_owned();
    let overlay_uuid: uuid::Uuid = owner
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_id($1)",
            &[&overlay_root_text],
        )
        .expect("derive overlay project id")
        .get(0);
    let overlay_id = overlay_uuid.to_string();
    cleanup_project(&mut owner, &overlay_id).expect("pre-clean overlay project");
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    api::upsert_project_seed(
        &mut owner,
        &machine_id,
        &overlay_id,
        &overlay_root,
        IndexWriteMode::Overlay,
    )
    .expect("seed overlay indexed project");
    let _overlay_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: overlay_id.clone(),
    };
    let mut managed = managed_overlay_principal(
        &mut owner,
        &database_url,
        &parent_id,
        &parent_root,
        &overlay_root,
        overlay_uuid,
    );
    let ctx = overlay_context(database_url, &parent_id, &overlay_id);
    pin_parent_files(
        &mut owner,
        &parent_id,
        &overlay_id,
        &["pkg/a.py", "pkg/b.py"],
    );

    let report = refresh_project_communities(managed.client(), &ctx)
        .expect("refresh overlay through managed principal");

    assert!(!report.skipped_unchanged);
    let rows = raw_rows(&mut owner, &overlay_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].community_id, 1);
    assert_eq!(rows[0].label, "parent model");
    assert_eq!(rows[0].label_source, LabelSource::Model);
    assert_eq!(project_state(&mut owner, &overlay_id).0, 40);
}

#[test]
#[serial_test::serial(serial_db)]
fn overlay_first_refresh_commits_when_partition_matches_parent() {
    let (mut conn, database_url, parent_id, _parent_cleanup) = seeded_project("match-parent");
    let (_, _, overlay_id, _overlay_cleanup) = seeded_project("match-overlay");
    let root = Path::new("/tmp").join(&parent_id);
    seed_file(&mut conn, &parent_id, &root, "pkg/a.py", &["pkg.b"]);
    seed_file(&mut conn, &parent_id, &root, "pkg/b.py", &["pkg.a"]);
    pin_parent_files(
        &mut conn,
        &parent_id,
        &overlay_id,
        &["pkg/a.py", "pkg/b.py"],
    );
    let parent_ctx = test_context(database_url.clone(), &parent_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &parent_ctx).expect("refresh parent");
    let parent_signature = project_state(&mut conn, &parent_id).1;
    let ctx = overlay_context(database_url, &parent_id, &overlay_id);

    let first = refresh_project_communities(&mut conn, &ctx).expect("first overlay refresh");
    let second = refresh_project_communities(&mut conn, &ctx).expect("second overlay refresh");

    assert!(!first.skipped_unchanged);
    assert!(!raw_rows(&mut conn, &overlay_id).is_empty());
    assert_eq!(project_state(&mut conn, &overlay_id).1, parent_signature);
    assert!(second.skipped_unchanged);
}

#[test]
#[serial_test::serial(serial_db)]
fn overlay_seed_reads_parent_snapshot_without_locking() {
    let (mut conn, database_url, parent_id, _parent_cleanup) = seeded_project("lock-parent");
    let (_, _, overlay_id, _overlay_cleanup) = seeded_project("lock-overlay");
    store_partition(
        &mut conn,
        &parent_id,
        vec![stored_row(&parent_id, 3, &["old.py"], "1111111111111111")],
        3,
        "old",
    );
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let parent_replace =
        db::begin_replace(&mut conn, &machine_id, &parent_id).expect("lock parent state");
    let (started_sender, started_receiver) = mpsc::channel();
    let (done_sender, done_receiver) = mpsc::channel();
    let seed_url = database_url.clone();
    let seed_overlay = overlay_id.clone();
    let seed_parent = parent_id.clone();
    let seed_machine = machine_id.clone();
    let seeder = thread::spawn(move || {
        let mut seed_conn = db::connect_readwrite(&seed_url).expect("seed connection");
        let mut overlay_replace = db::begin_replace(&mut seed_conn, &seed_machine, &seed_overlay)
            .expect("begin overlay replacement");
        started_sender.send(()).expect("signal seed start");
        overlay_replace
            .seed_from_parent(&seed_parent)
            .expect("seed parent rows");
        let result = (
            overlay_replace.watermark(),
            overlay_replace.prior()[0].community_id,
        );
        overlay_replace.skip().expect("rollback seed transaction");
        done_sender.send(result).expect("send seed result");
    });
    started_receiver.recv().expect("seeder started");
    assert_eq!(
        done_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("plain parent snapshot read does not wait for a parent row lock"),
        (3, 3)
    );
    parent_replace
        .commit(
            vec![stored_row(
                &parent_id,
                8,
                &["committed.py"],
                "2222222222222222",
            )],
            8,
            "committed",
        )
        .expect("commit parent replacement");
    seeder.join().expect("seeder thread");
}

#[test]
#[serial_test::serial(serial_db)]
fn overlay_seed_reads_coherent_parent_snapshot_across_replace_commit() {
    let (mut owner, database_url, parent_id, _parent_cleanup) = seeded_project("snapshot-parent");
    store_partition(
        &mut owner,
        &parent_id,
        vec![stored_row(&parent_id, 3, &["old.py"], "1111111111111111")],
        3,
        "old",
    );
    let parent_root = Path::new("/tmp").join(&parent_id);
    let overlay_root = Path::new("/tmp").join(format!("snapshot-overlay-{parent_id}"));
    let overlay_root_text = overlay_root.to_string_lossy().into_owned();
    let overlay_uuid: uuid::Uuid = owner
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_id($1)",
            &[&overlay_root_text],
        )
        .expect("derive overlay project id")
        .get(0);
    let overlay_id = overlay_uuid.to_string();
    cleanup_project(&mut owner, &overlay_id).expect("pre-clean overlay project");
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    api::upsert_project_seed(
        &mut owner,
        &machine_id,
        &overlay_id,
        &overlay_root,
        IndexWriteMode::Overlay,
    )
    .expect("seed overlay indexed project");
    let _overlay_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: overlay_id.clone(),
    };
    let mut managed = managed_overlay_principal(
        &mut owner,
        &database_url,
        &parent_id,
        &parent_root,
        &overlay_root,
        overlay_uuid,
    );
    let application_name = format!("gobby-parent-seed-snapshot-{overlay_uuid}");
    managed
        .client()
        .execute(
            "SELECT set_config('application_name', $1, false)",
            &[&application_name],
        )
        .expect("name managed seed connection");
    managed
        .client()
        .execute(
            "SELECT set_config('gobby.test_parent_seed_project', $1, false)",
            &[&parent_id],
        )
        .expect("target parent seed barrier");
    install_parent_seed_select_barrier(&mut owner, &mut managed);
    owner
        .query_one(
            "SELECT pg_advisory_lock($1)",
            &[&PARENT_SEED_BARRIER_LOCK_KEY],
        )
        .expect("hold parent seed barrier");
    let parent_replace =
        db::begin_replace(&mut owner, &machine_id, &parent_id).expect("begin parent replace");
    let (ready_sender, ready_receiver) = mpsc::channel();
    let (go_sender, go_receiver) = mpsc::channel();
    let seed_overlay = overlay_id.clone();
    let seed_parent = parent_id.clone();
    let seed_machine = machine_id.clone();
    let seeder = thread::spawn(move || {
        let mut overlay_replace = db::begin_replace(managed.client(), &seed_machine, &seed_overlay)
            .expect("begin overlay replacement");
        ready_sender.send(()).expect("signal seed ready");
        go_receiver.recv().expect("start parent seed");
        overlay_replace
            .seed_from_parent(&seed_parent)
            .expect("seed parent rows");
        let result = (
            overlay_replace.watermark(),
            overlay_replace.prior()[0].community_id,
        );
        overlay_replace.skip().expect("rollback seed transaction");
        result
    });
    ready_receiver.recv().expect("seeder ready");
    go_sender.send(()).expect("start seeder");
    let mut observer = db::connect_readwrite(&database_url).expect("observer connection");
    wait_for_advisory_waiter(&mut observer, &application_name);
    parent_replace
        .commit(
            vec![stored_row(
                &parent_id,
                8,
                &["committed.py"],
                "2222222222222222",
            )],
            8,
            "committed",
        )
        .expect("commit parent replacement");
    let unlocked: bool = owner
        .query_one(
            "SELECT pg_advisory_unlock($1)",
            &[&PARENT_SEED_BARRIER_LOCK_KEY],
        )
        .expect("release parent seed barrier")
        .get(0);
    assert!(unlocked);

    assert_eq!(
        seeder.join().expect("seeder thread"),
        (3, 3),
        "overlay seed must not combine a parent watermark and rows from different commits"
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn invalidate_removes_community_rows_with_project_state() {
    let (mut conn, _database_url, project_id, _cleanup) = seeded_project("invalidate");
    store_partition(
        &mut conn,
        &project_id,
        vec![stored_row(&project_id, 1, &["old.py"], "1111111111111111")],
        1,
        "old",
    );

    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    crate::index::indexer::invalidate(&mut conn, &machine_id, &project_id)
        .expect("invalidate project");

    let project_uuid = db::id_param(&project_id).expect("project id");
    let machine_uuid = db::id_param(&machine_id).expect("machine uuid");
    let communities: i64 = conn
        .query_one(
            "SELECT count(*) FROM code_communities WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid],
        )
        .expect("count communities")
        .get(0);
    let states: i64 = conn
        .query_one(
            "SELECT count(*) FROM code_indexed_project_states WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid],
        )
        .expect("count project states")
        .get(0);
    assert_eq!((communities, states), (0, 0));
}

#[test]
#[serial_test::serial(serial_db)]
fn edge_change_without_membership_change_rewrites_rows() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("edge-change");
    let root = Path::new("/tmp").join(&project_id);
    seed_clique(&mut conn, &project_id, &root, "a", true);
    seed_clique(&mut conn, &project_id, &root, "b", false);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &ctx).expect("first refresh");
    let before = raw_rows(&mut conn, &project_id);
    assert_eq!(before.len(), 2);

    let mut a0_imports = (1..5)
        .map(|index| format!("pkg.a{index}"))
        .collect::<Vec<_>>();
    a0_imports.push("pkg.b0".to_string());
    replace_imports(&mut conn, &project_id, "pkg/a0.py", &a0_imports);
    let a1_imports = (0..5)
        .filter(|index| *index != 1)
        .map(|index| format!("pkg.a{index}"))
        .collect::<Vec<_>>();
    replace_imports(&mut conn, &project_id, "pkg/a1.py", &a1_imports);
    let report = refresh_project_communities(&mut conn, &ctx).expect("edge-only refresh");
    let after = raw_rows(&mut conn, &project_id);

    assert!(!report.skipped_unchanged);
    assert_eq!(
        before
            .iter()
            .map(|row| &row.member_signature)
            .collect::<Vec<_>>(),
        after
            .iter()
            .map(|row| &row.member_signature)
            .collect::<Vec<_>>()
    );
    assert!(before.iter().zip(&after).any(|(left, right)| {
        left.internal_edges != right.internal_edges && left.cohesion != right.cohesion
    }));
    assert!(
        before
            .iter()
            .zip(&after)
            .any(|(left, right)| left.representatives != right.representatives)
    );
    assert!(
        before
            .iter()
            .zip(&after)
            .any(|(left, right)| left.boundary != right.boundary)
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn incremental_latency_experiment_reports_after() {
    let (Ok(root), Ok(file), Ok(project_id)) = (
        env::var("GCODE_LATENCY_CORPUS_ROOT"),
        env::var("GCODE_LATENCY_FILE"),
        env::var("GCODE_LATENCY_PROJECT_ID"),
    ) else {
        return;
    };
    let root = PathBuf::from(root);
    let database_url = crate::test_env::postgres_test_database_url("latency experiment");
    let mut conn = db::connect_readwrite(&database_url).expect("connect latency database");
    crate::test_env::seed_test_checkout(&mut conn, &project_id, &root)
        .expect("register latency test checkout");
    let ctx = latency_context(database_url, &project_id, &root);
    let request = || crate::index::indexer::IndexRequest {
        project_root: root.clone(),
        path_filter: None,
        explicit_files: vec![PathBuf::from(&file)],
        full: false,
        require_cpp_semantics: false,
        sync_projections: false,
    };

    crate::index::indexer::index_files(
        request(),
        &ctx,
        crate::index::indexer::IndexOptions::default(),
    )
    .expect("warm community refresh");
    for run in 1..=5 {
        let started = std::time::Instant::now();
        let outcome = crate::index::indexer::index_files(
            request(),
            &ctx,
            crate::index::indexer::IndexOptions::default(),
        )
        .expect("incremental single-file index");
        assert!(
            outcome
                .communities
                .as_deref()
                .is_some_and(|report| report.skipped_unchanged),
            "unchanged latency samples must exercise the partition-signature fast path"
        );
        println!(
            "latency mode=after run={run} elapsed_ms={} indexed={} skipped={} communities={:?}",
            started.elapsed().as_millis(),
            outcome.indexed_files,
            outcome.skipped_files,
            outcome.communities
        );
    }
}

#[test]
#[serial_test::serial(serial_db)]
fn churn_evidence_experiment() {
    let (Ok(source_root), Ok(anchor), Ok(project_id), Ok(corpus)) = (
        env::var("GCODE_CHURN_CORPUS_ROOT"),
        env::var("GCODE_CHURN_ANCHOR"),
        env::var("GCODE_CHURN_PROJECT_ID"),
        env::var("GCODE_CHURN_CORPUS"),
    ) else {
        return;
    };
    let database_url = crate::test_env::postgres_test_database_url("churn evidence experiment");
    let mut conn = db::connect_readwrite(&database_url).expect("connect churn database");
    let source_root = PathBuf::from(source_root);
    let scratch = tempfile::tempdir().expect("create disposable corpus copy");
    let root = scratch.path().join("corpus");
    copy_source_tree(&source_root, &root).expect("copy corpus source files");
    let _checkout_restore = rebind_checkout(&mut conn, &database_url, &project_id, &root);
    let ctx = latency_context(database_url, &project_id, &root);

    let first = run_churn_index(&ctx, &root, vec![PathBuf::from(&anchor)]);
    let rows_after_first = raw_rows(&mut conn, &project_id);
    let second = run_churn_index(&ctx, &root, vec![PathBuf::from(&anchor)]);
    let unchanged = raw_rows(&mut conn, &project_id);
    assert!(
        first
            .communities
            .as_deref()
            .is_some_and(|report| report.skipped_unchanged)
    );
    assert!(
        second
            .communities
            .as_deref()
            .is_some_and(|report| report.skipped_unchanged)
    );
    assert_eq!(rows_after_first, unchanged);
    println!(
        "churn corpus={corpus} phase=unchanged first={:?} second={:?} rows={}",
        first.communities,
        second.communities,
        unchanged.len()
    );

    let selected = unchanged
        .iter()
        .filter(|row| {
            row.members
                .iter()
                .filter(|member| member.ends_with(".py") && root.join(member).is_file())
                .count()
                >= 4
        })
        .max_by_key(|row| row.member_count)
        .expect("community with four Python files")
        .clone();
    let machine_id =
        db::id_param(&gobby_core::machine::read_local_machine_id().expect("local machine id"))
            .expect("machine UUID");
    let project_uuid = db::id_param(&project_id).expect("project UUID");
    conn.execute(
        "UPDATE code_communities
         SET label = 'Q1.4 model label', label_source = 'model',
             label_confidence = 0.99, label_model = 'q1.4-evidence',
             labeled_signature = member_signature, labeled_at = NOW()
         WHERE machine_id = $1 AND project_id = $2 AND community_id = $3",
        &[&machine_id, &project_uuid, &selected.community_id],
    )
    .expect("seed model label before rename");
    let labeled = read_for_context(&mut conn, &ctx).expect("read seeded model label");
    let labeled = labeled
        .iter()
        .find(|row| row.community_id == selected.community_id)
        .expect("seeded community remains readable");
    assert_eq!(labeled.label_source, LabelSource::Model);
    assert!(!labeled.label_stale);

    let renamed = selected
        .members
        .iter()
        .filter(|member| member.ends_with(".py") && root.join(member).is_file())
        .take(3)
        .enumerate()
        .map(|(index, old)| {
            let new = evidence_renamed_path(old, index);
            fs::rename(root.join(old), root.join(&new)).expect("rename community member");
            (old.clone(), new)
        })
        .collect::<Vec<_>>();
    assert_eq!(renamed.len(), 3);
    let rename_paths = renamed
        .iter()
        .flat_map(|(old, new)| [PathBuf::from(old), PathBuf::from(new)])
        .collect::<Vec<_>>();
    let rename_outcome = run_churn_index(&ctx, &root, rename_paths);
    let after_rename = raw_rows(&mut conn, &project_id);
    print_churn_diff(&corpus, "rename-three", &unchanged, &after_rename);
    let renamed_raw = after_rename
        .iter()
        .find(|row| row.community_id == selected.community_id)
        .expect("renamed community keeps its id");
    assert_eq!(renamed_raw.label_source, LabelSource::Model);
    assert_ne!(renamed_raw.member_signature, selected.member_signature);
    let renamed_view = read_for_context(&mut conn, &ctx).expect("read stale model label");
    let renamed_view = renamed_view
        .iter()
        .find(|row| row.community_id == selected.community_id)
        .expect("renamed community remains readable");
    assert!(renamed_view.label_stale);
    assert_eq!(renamed_view.label_source, LabelSource::Deterministic);
    println!(
        "churn corpus={corpus} phase=rename-three report={:?} community_id={} label_stale={} stored_label_source={} read_label_source={}",
        rename_outcome.communities,
        selected.community_id,
        renamed_view.label_stale,
        renamed_raw.label_source.as_str(),
        renamed_view.label_source.as_str()
    );

    let selected_module = python_module_name(&renamed[0].1);
    let added = format!("q14_{corpus}_added.py");
    fs::write(root.join(&added), format!("import {selected_module}\n"))
        .expect("write one added file");
    let add_outcome = run_churn_index(&ctx, &root, vec![PathBuf::from(&added)]);
    let after_add = raw_rows(&mut conn, &project_id);
    print_churn_diff(&corpus, "add-one", &after_rename, &after_add);
    assert!(after_add.iter().any(|row| row.members.contains(&added)));
    println!(
        "churn corpus={corpus} phase=add-one report={:?} added={added}",
        add_outcome.communities
    );

    let retired = after_add
        .iter()
        .filter(|row| row.member_count == 1)
        .find_map(|row| {
            let member = row.members.first()?;
            (member.ends_with(".py") && root.join(member).is_file())
                .then(|| (row.community_id, member.clone()))
        })
        .expect("single-file community to retire");
    fs::remove_file(root.join(&retired.1)).expect("delete singleton community member");
    let unrelated_a = format!("q14_{corpus}_unrelated_a.py");
    let unrelated_b = format!("q14_{corpus}_unrelated_b.py");
    let unrelated_a_module = python_module_name(&unrelated_a);
    let unrelated_b_module = python_module_name(&unrelated_b);
    fs::write(
        root.join(&unrelated_a),
        format!("import {unrelated_b_module}\n"),
    )
    .expect("write unrelated member A");
    fs::write(
        root.join(&unrelated_b),
        format!("import {unrelated_a_module}\n"),
    )
    .expect("write unrelated member B");
    let retire_outcome = run_churn_index(
        &ctx,
        &root,
        vec![
            PathBuf::from(&retired.1),
            PathBuf::from(&unrelated_a),
            PathBuf::from(&unrelated_b),
        ],
    );
    let after_retire = raw_rows(&mut conn, &project_id);
    print_churn_diff(
        &corpus,
        "retire-and-add-unrelated",
        &after_add,
        &after_retire,
    );
    assert!(after_retire.iter().all(|row| row.community_id != retired.0));
    let unrelated = after_retire
        .iter()
        .find(|row| row.members.contains(&unrelated_a) && row.members.contains(&unrelated_b))
        .expect("unrelated files form a new community");
    assert_ne!(unrelated.community_id, retired.0);
    println!(
        "churn corpus={corpus} phase=retire-and-add-unrelated report={:?} retired_id={} new_id={} deleted={} new_members={:?}",
        retire_outcome.communities, retired.0, unrelated.community_id, retired.1, unrelated.members
    );
}

#[test]
#[serial_test::serial(serial_db)]
fn stale_model_label_reads_as_deterministic() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("stale-label");
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let machine_uuid = db::id_param(&machine_id).expect("machine uuid");
    let project_uuid = db::id_param(&project_id).expect("project uuid");
    let members = vec!["src/api.rs".to_string(), "src/model.rs".to_string()];
    let representatives = vec!["src/api.rs".to_string()];
    let candidates = vec!["api".to_string(), "model".to_string()];
    let boundary = "[]";
    conn.execute(
        "INSERT INTO code_communities (
            machine_id, project_id, community_id, member_count, members,
            representatives, internal_edges, cohesion, boundary, member_signature,
            label_deterministic, label, label_source, label_confidence, label_model,
            label_candidates, labeled_signature
         ) VALUES (
            $1, $2, 7, 2, $3, $4, 1, 1.0, $5::text::jsonb, '1111111111111111',
            'api', 'domain model', 'model', 0.91, 'labeler-v1', $6,
            '2222222222222222'
         )",
        &[
            &machine_uuid,
            &project_uuid,
            &members,
            &representatives,
            &boundary,
            &candidates,
        ],
    )
    .expect("seed stale model label");

    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    let rows = read_for_context(&mut conn, &ctx).expect("read communities");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "api");
    assert_eq!(rows[0].label_source, LabelSource::Deterministic);
    assert_eq!(rows[0].label_confidence, None);
    assert_eq!(rows[0].label_model, None);
    assert!(rows[0].label_stale);

    let stored = conn
        .query_one(
            "SELECT label, label_source, label_confidence, label_model
             FROM code_communities
             WHERE machine_id = $1 AND project_id = $2 AND community_id = 7",
            &[&machine_uuid, &project_uuid],
        )
        .expect("read stored row");
    assert_eq!(stored.get::<_, String>(0), "domain model");
    assert_eq!(stored.get::<_, String>(1), "model");
    assert_eq!(stored.get::<_, Option<f64>>(2), Some(0.91));
    assert_eq!(
        stored.get::<_, Option<String>>(3).as_deref(),
        Some("labeler-v1")
    );
}

pub(crate) fn seeded_project(prefix: &str) -> (postgres::Client, String, String, ProjectCleanup) {
    let database_url = crate::test_env::postgres_test_database_url("community refresh tests");
    let mut conn = db::connect_readwrite(&database_url).expect("connect to test database");
    let project_id = unique_test_uuid(prefix);
    cleanup_project(&mut conn, &project_id).expect("pre-clean project");
    let root = PathBuf::from(format!("/tmp/{project_id}"));
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &project_id,
        &root,
        IndexWriteMode::Overlay,
    )
    .expect("seed indexed project");
    let cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: project_id.clone(),
    };
    (conn, database_url, project_id, cleanup)
}

fn test_context(database_url: String, project_id: &str, index_scope: ProjectIndexScope) -> Context {
    Context {
        database_url,
        project_root: Path::new("/tmp").join(project_id),
        project_id: project_id.to_string(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: gobby_core::machine::read_local_machine_id().expect("read machine id"),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope,
    }
}

fn overlay_context(database_url: String, parent_id: &str, overlay_id: &str) -> Context {
    let parent_root = Path::new("/tmp").join(parent_id);
    let overlay_root = Path::new("/tmp").join(overlay_id);
    test_context(
        database_url,
        parent_id,
        ProjectIndexScope::Overlay {
            overlay_project_id: overlay_id.to_string(),
            overlay_root,
            parent_project_id: parent_id.to_string(),
            parent_root,
        },
    )
}

fn latency_context(database_url: String, project_id: &str, root: &Path) -> Context {
    Context {
        database_url,
        project_root: root.to_path_buf(),
        project_id: project_id.to_string(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: gobby_core::machine::read_local_machine_id().expect("read machine id"),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: ProjectIndexScope::Single,
    }
}

fn seeded_content_hash(file_path: &str) -> String {
    format!("hash-{}", file_path.replace('/', "-"))
}

/// Pins parent files at the content `seed_file` indexed them with, the way
/// `gcode pin` records what an overlay serves for a path it does not shadow.
fn pin_parent_files(
    conn: &mut postgres::Client,
    parent_id: &str,
    overlay_id: &str,
    file_paths: &[&str],
) {
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    for &file_path in file_paths {
        conn.execute(
            "INSERT INTO code_overlay_pins
                (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &db::id_param(&machine_id).expect("machine id"),
                &db::id_param(overlay_id).expect("overlay id"),
                &file_path,
                &db::id_param(parent_id).expect("parent id"),
                &seeded_content_hash(file_path),
            ],
        )
        .expect("pin parent file");
    }
}

fn seed_file(
    conn: &mut postgres::Client,
    project_id: &str,
    root: &Path,
    file_path: &str,
    modules: &[&str],
) {
    let content_hash = seeded_content_hash(file_path);
    let file = IndexedFile {
        id: IndexedFile::make_id(project_id, file_path, &content_hash),
        project_id: project_id.to_string(),
        file_path: file_path.to_string(),
        language: "python".to_string(),
        content_hash: content_hash.clone(),
        symbol_count: 0,
        byte_size: 1,
        indexed_at: String::new(),
    };
    api::upsert_file(conn, &file).expect("seed indexed file");
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    api::file_state::upsert_file_state(conn, &machine_id, &file, root, IndexWriteMode::Overlay)
        .expect("seed file state");
    let imports = modules
        .iter()
        .map(|module| ImportRelation {
            file_path: file_path.to_string(),
            module_name: (*module).to_string(),
        })
        .collect::<Vec<_>>();
    api::upsert_imports(conn, project_id, file_path, &content_hash, &imports)
        .expect("seed imports");
}

fn replace_imports(
    conn: &mut postgres::Client,
    project_id: &str,
    file_path: &str,
    modules: &[String],
) {
    let content_hash = format!("hash-{}", file_path.replace('/', "-"));
    let imports = modules
        .iter()
        .map(|module| ImportRelation {
            file_path: file_path.to_string(),
            module_name: module.clone(),
        })
        .collect::<Vec<_>>();
    api::upsert_imports(conn, project_id, file_path, &content_hash, &imports)
        .expect("replace imports");
}

fn seed_clique(
    conn: &mut postgres::Client,
    project_id: &str,
    root: &Path,
    prefix: &str,
    omit_first_pair: bool,
) {
    for source in 0..5 {
        let modules = (0..5)
            .filter(|target| *target != source)
            .filter(|target| !(omit_first_pair && source < 2 && *target < 2))
            .map(|target| format!("pkg.{prefix}{target}"))
            .collect::<Vec<_>>();
        let refs = modules.iter().map(String::as_str).collect::<Vec<_>>();
        seed_file(
            conn,
            project_id,
            root,
            &format!("pkg/{prefix}{source}.py"),
            &refs,
        );
    }
}

fn store_partition(
    conn: &mut postgres::Client,
    project_id: &str,
    rows: Vec<StoredCommunity>,
    watermark: i32,
    signature: &str,
) {
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    db::begin_replace(conn, &machine_id, project_id)
        .expect("begin stored partition")
        .commit(rows, watermark, signature)
        .expect("store partition");
}

fn stored_row(
    project_id: &str,
    community_id: i32,
    members: &[&str],
    member_signature: &str,
) -> StoredCommunity {
    StoredCommunity {
        machine_id: gobby_core::machine::read_local_machine_id().expect("machine id"),
        project_id: project_id.to_string(),
        community_id,
        member_count: members.len(),
        members: members.iter().map(|member| (*member).to_string()).collect(),
        representatives: members.iter().map(|member| (*member).to_string()).collect(),
        internal_edges: members.len().saturating_sub(1),
        cohesion: 1.0,
        boundary: Vec::new(),
        member_signature: member_signature.to_string(),
        label_deterministic: members[0].to_string(),
        label: members[0].to_string(),
        label_source: LabelSource::Deterministic,
        label_confidence: None,
        label_model: None,
        label_candidates: vec![members[0].to_string()],
        labeled_signature: None,
        labeled_at: None,
        label_attempted_at: None,
        refreshed_at: SystemTime::now(),
        label_stale: false,
    }
}

fn raw_rows(conn: &mut postgres::Client, project_id: &str) -> Vec<StoredCommunity> {
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    db::read_project_communities(conn, &machine_id, project_id).expect("read stored communities")
}

fn project_state(conn: &mut postgres::Client, project_id: &str) -> (i32, Option<String>) {
    let machine_id =
        db::id_param(&gobby_core::machine::read_local_machine_id().expect("machine id"))
            .expect("machine uuid");
    let project_id = db::id_param(project_id).expect("project uuid");
    let row = conn
        .query_one(
            "SELECT community_id_watermark, partition_signature
             FROM code_indexed_project_states
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_id, &project_id],
        )
        .expect("read project state");
    (row.get(0), row.get(1))
}

fn run_churn_index(ctx: &Context, root: &Path, explicit_files: Vec<PathBuf>) -> IndexOutcome {
    crate::index::indexer::index_files(
        crate::index::indexer::IndexRequest {
            project_root: root.to_path_buf(),
            path_filter: None,
            explicit_files,
            full: false,
            require_cpp_semantics: false,
            sync_projections: false,
        },
        ctx,
        crate::index::indexer::IndexOptions::default(),
    )
    .expect("run churn index")
}

fn copy_source_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(
            name.as_ref(),
            ".git"
                | ".gobby"
                | ".venv"
                | "node_modules"
                | "target"
                | "dist"
                | "build"
                | "__pycache__"
        ) || name.starts_with(".evidence-")
        {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_source_tree(&entry.path(), &target)?;
        } else if source_file_for_evidence(&entry.path()) {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn source_file_for_evidence(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, ".gitignore" | "pyproject.toml" | "Cargo.toml"))
        || path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension,
                    "c" | "cc"
                        | "cpp"
                        | "cs"
                        | "go"
                        | "h"
                        | "hpp"
                        | "java"
                        | "js"
                        | "jsx"
                        | "kt"
                        | "kts"
                        | "mjs"
                        | "php"
                        | "py"
                        | "rb"
                        | "rs"
                        | "scala"
                        | "sh"
                        | "swift"
                        | "ts"
                        | "tsx"
                )
            })
}

fn rebind_checkout(
    conn: &mut postgres::Client,
    database_url: &str,
    project_id: &str,
    root: &Path,
) -> CheckoutRootRestore {
    let machine_id =
        db::id_param(&gobby_core::machine::read_local_machine_id().expect("local machine id"))
            .expect("machine UUID");
    let project_uuid = db::id_param(project_id).expect("project UUID");
    let row = conn
        .query_one(
            "SELECT root_path FROM project_checkouts
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_id, &project_uuid],
        )
        .expect("read original checkout root");
    let original_root = row.get::<_, String>(0);
    let root = root.to_string_lossy().to_string();
    assert_eq!(
        conn.execute(
            "UPDATE project_checkouts SET root_path = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_id, &project_uuid, &root],
        )
        .expect("bind disposable checkout"),
        1
    );
    CheckoutRootRestore {
        database_url: database_url.to_string(),
        machine_id,
        project_id: project_uuid,
        original_root,
    }
}

fn evidence_renamed_path(path: &str, index: usize) -> String {
    let path = Path::new(path);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("UTF-8 file stem");
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .expect("file extension");
    path.with_file_name(format!("{stem}_q14_renamed_{index}.{extension}"))
        .to_string_lossy()
        .to_string()
}

fn python_module_name(path: &str) -> String {
    let path = path.strip_prefix("src/").unwrap_or(path);
    path.strip_suffix(".py")
        .unwrap_or(path)
        .replace('/', ".")
        .trim_end_matches(".__init__")
        .to_string()
}

fn print_churn_diff(
    corpus: &str,
    phase: &str,
    before: &[StoredCommunity],
    after: &[StoredCommunity],
) {
    let before = before
        .iter()
        .map(|row| (row.community_id, row))
        .collect::<BTreeMap<_, _>>();
    let after = after
        .iter()
        .map(|row| (row.community_id, row))
        .collect::<BTreeMap<_, _>>();
    let ids = before
        .keys()
        .chain(after.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    let diffs = ids
        .into_iter()
        .filter_map(|community_id| {
            let previous = before.get(&community_id).copied();
            let current = after.get(&community_id).copied();
            let previous_value = previous.map(community_evidence);
            let current_value = current.map(community_evidence);
            (previous_value != current_value).then(|| {
                let previous_members = previous
                    .map(|row| row.members.iter().cloned().collect::<BTreeSet<_>>())
                    .unwrap_or_default();
                let current_members = current
                    .map(|row| row.members.iter().cloned().collect::<BTreeSet<_>>())
                    .unwrap_or_default();
                serde_json::json!({
                    "community_id": community_id,
                    "members_added": current_members.difference(&previous_members).collect::<Vec<_>>(),
                    "members_removed": previous_members.difference(&current_members).collect::<Vec<_>>(),
                    "before": previous_value,
                    "after": current_value,
                })
            })
        })
        .collect::<Vec<_>>();
    println!(
        "churn-diff corpus={corpus} phase={phase} {}",
        serde_json::to_string(&diffs).expect("serialize churn row diffs")
    );
}

fn community_evidence(row: &StoredCommunity) -> serde_json::Value {
    serde_json::json!({
        "community_id": row.community_id,
        "member_count": row.member_count,
        "representatives": row.representatives,
        "internal_edges": row.internal_edges,
        "cohesion": row.cohesion,
        "boundary": row.boundary,
        "member_signature": row.member_signature,
        "label_deterministic": row.label_deterministic,
        "label": row.label,
        "label_source": row.label_source.as_str(),
        "label_confidence": row.label_confidence,
        "label_model": row.label_model,
        "label_candidates": row.label_candidates,
        "labeled_signature": row.labeled_signature,
    })
}

fn unique_test_uuid(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_nanos();
    uuid::Uuid::new_v5(
        &models::CODE_INDEX_UUID_NAMESPACE,
        format!("community-{prefix}-{}-{nanos}", std::process::id()).as_bytes(),
    )
    .to_string()
}

pub(crate) fn managed_overlay_principal(
    owner: &mut postgres::Client,
    database_url: &str,
    parent_id: &str,
    parent_root: &Path,
    overlay_root: &Path,
    expected_overlay_id: uuid::Uuid,
) -> ManagedPrincipal {
    managed_principal(
        owner,
        database_url,
        parent_id,
        parent_root,
        overlay_root,
        Some(expected_overlay_id),
    )
}

fn managed_principal(
    owner: &mut postgres::Client,
    database_url: &str,
    parent_id: &str,
    parent_root: &Path,
    overlay_root: &Path,
    expected_overlay_id: Option<uuid::Uuid>,
) -> ManagedPrincipal {
    let machine_id =
        db::id_param(&gobby_core::machine::read_local_machine_id().expect("machine id"))
            .expect("machine uuid");
    let parent_id = db::id_param(parent_id).expect("parent id");
    let session_id = uuid::Uuid::new_v4();
    let worktree_id = uuid::Uuid::new_v4();
    let execution_id = uuid::Uuid::new_v4();
    let password = format!("gobby-community-test-{}", uuid::Uuid::new_v4().simple());
    let parent_root = parent_root.to_string_lossy().into_owned();
    let overlay_root = overlay_root.to_string_lossy().into_owned();
    let external_id = format!("community-managed-{session_id}");

    owner
        .execute(
            "INSERT INTO projects(id, name) VALUES ($1, $2)",
            &[&parent_id, &format!("community-managed-{parent_id}")],
        )
        .expect("seed managed principal project");
    owner
        .execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[&machine_id, &parent_id, &parent_root],
        )
        .expect("seed managed principal checkout");
    owner
        .execute(
            "INSERT INTO sessions(id, external_id, machine_id, source, project_id)
             VALUES ($1, $2, $3, 'test', $4)",
            &[&session_id, &external_id, &machine_id, &parent_id],
        )
        .expect("seed managed principal session");
    if expected_overlay_id.is_some() {
        owner
            .execute(
                "INSERT INTO worktrees(
                 id, project_id, machine_id, branch_name, worktree_path, agent_session_id
             ) VALUES ($1, $2, $3, $4, $5, $6)",
                &[
                    &worktree_id,
                    &parent_id,
                    &machine_id,
                    &format!("community-managed-{worktree_id}"),
                    &overlay_root,
                    &session_id,
                ],
            )
            .expect("seed managed principal worktree");
    }
    let issued = owner
        .query_one(
            "SELECT role_name::TEXT, credential_generation
             FROM gobby_agent_auth.issue_tool_principal(
                 $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4
             )",
            &[&execution_id, &session_id, &machine_id, &password],
        )
        .expect("issue managed gcode principal");
    let role_name: String = issued.get(0);
    let credential_generation: i32 = issued.get(1);
    let bound_overlay_id: Option<uuid::Uuid> = owner
        .query_one(
            "SELECT code_overlay_project_id
             FROM gobby_agent_auth.principal_bindings
             WHERE managed_execution_id = $1",
            &[&execution_id],
        )
        .expect("read managed principal binding")
        .get(0);
    assert_eq!(bound_overlay_id, expected_overlay_id);

    let mut config = database_url
        .parse::<postgres::Config>()
        .expect("parse test database URL");
    config.user(&role_name).password(&password);
    let client = config
        .connect(postgres::NoTls)
        .expect("connect as managed gcode principal");
    ManagedPrincipal {
        client: Some(client),
        managed_database_url: format!(
            "{database_url}{}user={role_name}&password={password}",
            if database_url.contains('?') { '&' } else { '?' }
        ),
        database_url: database_url.to_string(),
        role_name,
        execution_id,
        credential_generation,
        session_id,
        worktree_id,
        machine_id,
        project_id: parent_id,
    }
}

const PARENT_SEED_BARRIER_LOCK_KEY: i64 = 22_595;

fn wait_for_advisory_waiter(conn: &mut postgres::Client, application_name: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let waiting: bool = conn
            .query_one(
                "SELECT EXISTS (
                     SELECT 1
                     FROM pg_stat_activity
                     WHERE application_name = $1
                       AND wait_event_type = 'Lock'
                       AND wait_event = 'advisory'
                 )",
                &[&application_name],
            )
            .expect("observe managed seed connection")
            .get(0);
        if waiting {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("managed seed connection did not wait on the parent snapshot barrier");
}

fn install_parent_seed_select_barrier(
    owner: &mut postgres::Client,
    managed: &mut ManagedPrincipal,
) {
    let role_name = managed.role_name.clone();
    let privileges = owner
        .query_one(
            "SELECT
                 format('GRANT TEMPORARY ON DATABASE %I TO %I', current_database(), $1::text),
                 format('REVOKE TEMPORARY ON DATABASE %I FROM %I', current_database(), $1::text)",
            &[&role_name],
        )
        .expect("format managed role TEMPORARY privilege statements");
    let grant: String = privileges.get(0);
    let revoke: String = privileges.get(1);
    owner
        .batch_execute(&grant)
        .expect("grant managed role TEMPORARY privilege");
    let installed = managed.client().batch_execute(
        "CREATE TEMP TABLE gobby_test_parent_seed_barrier_init(value integer);
             DROP TABLE gobby_test_parent_seed_barrier_init;
             CREATE FUNCTION pg_temp.gobby_test_parent_seed_barrier(row_project_id uuid)
             RETURNS boolean
             LANGUAGE plpgsql
             VOLATILE
             AS $function$
             BEGIN
                 IF row_project_id::text =
                    current_setting('gobby.test_parent_seed_project', true)
                 THEN
                     PERFORM pg_advisory_xact_lock(22595);
                 END IF;
                 RETURN TRUE;
             END
             $function$;
             CREATE TEMP VIEW code_indexed_project_states AS
             SELECT state.*
             FROM public.code_indexed_project_states AS state
             WHERE pg_temp.gobby_test_parent_seed_barrier(state.project_id);",
    );
    owner
        .batch_execute(&revoke)
        .expect("revoke managed role TEMPORARY privilege");
    installed.expect("install connection-local parent seed SELECT barrier");
}

pub(crate) struct ProjectCleanup {
    database_url: String,
    project_id: String,
}

struct ReaderAssignmentCleanup {
    database_url: String,
    reader_id: uuid::Uuid,
    writer_id: uuid::Uuid,
    task_id: uuid::Uuid,
    run_id: uuid::Uuid,
    worktree_id: uuid::Uuid,
}

impl Drop for ReaderAssignmentCleanup {
    fn drop(&mut self) {
        if let Ok(mut owner) = db::connect_readwrite(&self.database_url) {
            let _ = owner.execute(
                "UPDATE sessions SET agent_run_id = NULL WHERE id = $1",
                &[&self.reader_id],
            );
            for (statement, id) in [
                ("DELETE FROM tasks WHERE id = $1", self.task_id),
                ("DELETE FROM agent_runs WHERE id = $1", self.run_id),
                ("DELETE FROM worktrees WHERE id = $1", self.worktree_id),
                ("DELETE FROM sessions WHERE id = $1", self.writer_id),
            ] {
                let _ = owner.execute(statement, &[&id]);
            }
        }
    }
}

pub(crate) struct ManagedPrincipal {
    client: Option<postgres::Client>,
    pub(crate) managed_database_url: String,
    database_url: String,
    role_name: String,
    pub(crate) execution_id: uuid::Uuid,
    credential_generation: i32,
    pub(crate) session_id: uuid::Uuid,
    worktree_id: uuid::Uuid,
    pub(crate) machine_id: uuid::Uuid,
    project_id: uuid::Uuid,
}

impl ManagedPrincipal {
    fn client(&mut self) -> &mut postgres::Client {
        self.client.as_mut().expect("managed principal connection")
    }
}

struct CheckoutRootRestore {
    database_url: String,
    machine_id: uuid::Uuid,
    project_id: uuid::Uuid,
    original_root: String,
}

impl Drop for CheckoutRootRestore {
    fn drop(&mut self) {
        if let Ok(mut conn) = db::connect_readwrite(&self.database_url) {
            let _ = conn.execute(
                "UPDATE project_checkouts SET root_path = $3
                 WHERE machine_id = $1 AND project_id = $2",
                &[&self.machine_id, &self.project_id, &self.original_root],
            );
            let _ = conn.execute(
                "UPDATE code_indexed_project_states SET root_path = $3
                 WHERE machine_id = $1 AND project_id = $2",
                &[&self.machine_id, &self.project_id, &self.original_root],
            );
        }
    }
}

impl Drop for ProjectCleanup {
    fn drop(&mut self) {
        if let Ok(mut conn) = gobby_core::postgres::connect_readwrite(&self.database_url) {
            let _ = cleanup_project(&mut conn, &self.project_id);
        }
    }
}

impl Drop for ManagedPrincipal {
    fn drop(&mut self) {
        self.client.take();
        if let Ok(mut owner) = db::connect_readwrite(&self.database_url) {
            let _ = owner.query_opt(
                "SELECT gobby_agent_auth.revoke_principal($1, $2)",
                &[&self.execution_id, &self.credential_generation],
            );
            let _ = owner.execute("DELETE FROM worktrees WHERE id = $1", &[&self.worktree_id]);
            let _ = owner.execute("DELETE FROM sessions WHERE id = $1", &[&self.session_id]);
            let _ = owner.execute(
                "DELETE FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
                &[&self.machine_id, &self.project_id],
            );
            let _ = owner.execute("DELETE FROM projects WHERE id = $1", &[&self.project_id]);
        }
    }
}

fn cleanup_project(conn: &mut postgres::Client, project_id: &str) -> anyhow::Result<()> {
    let project_id = db::id_param(project_id)?;
    conn.execute(
        "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1 OR source_project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_communities WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_indexed_project_states WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_indexed_projects WHERE id = $1",
        &[&project_id],
    )?;
    Ok(())
}

/// Each stored community's members and physical row version (`xmin`), keyed by id, so a test
/// can tell an untouched row from one deleted and reinserted with equal values.
fn community_row_versions(
    conn: &mut postgres::Client,
    project_id: &str,
) -> BTreeMap<i32, (Vec<String>, String)> {
    let project_id = db::id_param(project_id).expect("project uuid");
    conn.query(
        "SELECT community_id, members, xmin::text
         FROM code_communities
         WHERE project_id = $1",
        &[&project_id],
    )
    .expect("read community row versions")
    .iter()
    .map(|row| (row.get(0), (row.get(1), row.get(2))))
    .collect()
}

#[test]
#[serial_test::serial(serial_db)]
fn edge_change_inside_one_community_rewrites_only_that_row() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("edge-diff");
    let root = Path::new("/tmp").join(&project_id);
    seed_clique(&mut conn, &project_id, &root, "a", true);
    seed_clique(&mut conn, &project_id, &root, "b", false);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &ctx).expect("first refresh");
    let before = community_row_versions(&mut conn, &project_id);
    assert_eq!(before.len(), 2);

    // a0 gains its missing import of a1: one more edge inside community a, none across.
    let a0_imports = (1..5)
        .map(|index| format!("pkg.a{index}"))
        .collect::<Vec<_>>();
    replace_imports(&mut conn, &project_id, "pkg/a0.py", &a0_imports);
    let report = refresh_project_communities(&mut conn, &ctx).expect("edge-only refresh");
    let after = community_row_versions(&mut conn, &project_id);

    assert!(!report.skipped_unchanged);
    assert_eq!(
        (report.new_ids, report.retired_ids, report.changed),
        (0, 0, 1)
    );
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>(),
        "both community ids survive"
    );
    for (id, (members, version)) in &before {
        let after_version = &after[id].1;
        if members.iter().any(|member| member == "pkg/a0.py") {
            assert_ne!(
                version, after_version,
                "community a changed, so its row is rewritten"
            );
        } else {
            assert_eq!(
                version, after_version,
                "community b is unchanged, so its row version stays in place"
            );
        }
    }
}

#[test]
#[serial_test::serial(serial_db)]
fn retired_community_is_deleted_and_project_state_advances() {
    let (mut conn, database_url, project_id, _cleanup) = seeded_project("retire-diff");
    let root = Path::new("/tmp").join(&project_id);
    seed_clique(&mut conn, &project_id, &root, "a", false);
    seed_file(&mut conn, &project_id, &root, "pkg/c.py", &["pkg.d"]);
    seed_file(&mut conn, &project_id, &root, "pkg/d.py", &["pkg.c"]);
    let ctx = test_context(database_url, &project_id, ProjectIndexScope::Single);
    refresh_project_communities(&mut conn, &ctx).expect("first refresh");
    let before = community_row_versions(&mut conn, &project_id);
    assert_eq!(before.len(), 2);
    let (watermark_before, signature_before) = project_state(&mut conn, &project_id);
    let id_holding = |rows: &BTreeMap<i32, (Vec<String>, String)>, path: &str| {
        rows.iter()
            .find(|(_, (members, _))| members.iter().any(|member| member == path))
            .map(|(id, _)| *id)
            .expect("community holding path")
    };
    let a_id = id_holding(&before, "pkg/a0.py");
    let cd_id = id_holding(&before, "pkg/c.py");

    // c and d leave the tree, so the {c, d} community has no successor.
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    for path in ["pkg/c.py", "pkg/d.py"] {
        let deleted = api::file_state::delete_file_state(
            &mut conn,
            &machine_id,
            &project_id,
            path,
            &root,
            IndexWriteMode::Overlay,
        )
        .expect("delete file state");
        assert!(deleted, "{path} left the visible tree");
    }
    let report = refresh_project_communities(&mut conn, &ctx).expect("retire refresh");
    let after = community_row_versions(&mut conn, &project_id);

    assert!(!report.skipped_unchanged);
    assert_eq!((report.new_ids, report.retired_ids), (0, 1));
    assert_eq!(after.keys().copied().collect::<Vec<_>>(), vec![a_id]);
    assert!(
        !after.contains_key(&cd_id),
        "the retired community's row is deleted"
    );
    let (watermark_after, signature_after) = project_state(&mut conn, &project_id);
    assert_eq!(
        watermark_after, watermark_before,
        "no id is issued, and the watermark never recycles the retired one"
    );
    assert_ne!(
        signature_after, signature_before,
        "the new partition signature is stored with the rows"
    );
    assert!(
        refresh_project_communities(&mut conn, &ctx)
            .expect("settled refresh")
            .skipped_unchanged
    );
}
