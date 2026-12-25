use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::falkor_store::isolated_falkor;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use uuid::Uuid;

use super::*;
use crate::commands::graph::clear_project_graph;
use crate::config::{Context, ProjectIndexScope};
use crate::graph::code_graph::with_code_graph;
use crate::index_lock::{IndexLockPolicy, ProjectFileLockSet, lock_project_files};
use crate::index_pending;
use crate::models::ImportRelation;
use crate::test_env::{captured_logs, clear_captured_logs};

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OTHER_MACHINE: &str = "0c9e2d41-8a7b-4f3c-b1d2-5e6f7a8b9c02";
const PROJECT: &str = "4b3a2c1d-0e9f-4a8b-9c7d-6e5f4a3b2c1d";
const PARENT: &str = "7c6b5a49-3827-4615-a4b3-c2d1e0f9a8b7";

fn database() -> (RunDatabase, Client) {
    let base = database_url_for_tests().expect("isolated DATABASE_URL");
    let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
        .expect("guarded test hub");
    let run = start_run_database(&guard).expect("run database");
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    gobby_core::schema::SchemaRunner::new(&mut conn, "public")
        .expect("schema runner")
        .with_catalog_lock_wait(
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()
        .expect("apply schema");
    let owner = Uuid::new_v4();
    conn.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'job-trigger@example.invalid', 'fixture', 'fixture')",
        &[&owner],
    )
    .expect("machine owner");
    for machine in [MACHINE, OTHER_MACHINE] {
        conn.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&uuid(machine), &owner],
        )
        .expect("machine");
    }
    (run, conn)
}

fn uuid(value: &str) -> Uuid {
    Uuid::parse_str(value).expect("fixture uuid")
}

/// Registers `root` as `machine`'s checkout of `project_id`.
fn register(conn: &mut Client, machine: &str, project_id: &str, root: &Path) {
    conn.execute(
        "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
        &[&uuid(project_id), &format!("job-trigger-{project_id}")],
    )
    .expect("registry project");
    conn.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&uuid(machine), &uuid(project_id), &root.to_string_lossy()],
    )
    .expect("checkout");
}

/// Writes `.gobby/project.json` naming `project_id`, as `gobby init` does.
fn mark_project(root: &Path, project_id: &str) {
    write(
        root,
        ".gobby/project.json",
        &format!("{{\"id\": \"{project_id}\"}}"),
    );
}

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent");
    std::fs::write(path, contents).expect("write file");
}

fn canonical(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().canonicalize().expect("canonical root")
}

fn paths(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

/// `machine`'s selected files of `project_id`, with each version's sync flags.
fn states(conn: &mut Client, machine: &str, project_id: &str) -> Vec<(String, bool, bool)> {
    conn.query(
        "SELECT fs.file_path, f.graph_synced, f.vectors_synced
         FROM code_indexed_file_states fs
         JOIN code_indexed_files f
           ON f.project_id = fs.project_id
          AND f.file_path = fs.file_path
          AND f.content_hash = fs.content_hash
         WHERE fs.machine_id = $1 AND fs.project_id = $2
         ORDER BY fs.file_path",
        &[&uuid(machine), &uuid(project_id)],
    )
    .expect("file states")
    .iter()
    .map(|row| (row.get(0), row.get(1), row.get(2)))
    .collect()
}

fn selected(conn: &mut Client, machine: &str, project_id: &str) -> Vec<String> {
    states(conn, machine, project_id)
        .into_iter()
        .map(|(path, _, _)| path)
        .collect()
}

/// Holds `files`' advisory locks for the hub machine from a separate connection, as a
/// concurrent `gcode index --files` run would.
fn hold(database_url: &str, root: &Path, files: &[&str]) -> ProjectFileLockSet {
    let ctx = Context::for_machine(
        database_url,
        MACHINE,
        PROJECT,
        root.to_path_buf(),
        ProjectIndexScope::Single,
    );
    let held = lock_project_files(
        &ctx,
        &paths(files),
        IndexLockPolicy::BriefTry {
            total_wait: Duration::from_secs(5),
            poll: Duration::from_millis(50),
        },
    )
    .expect("hold file locks");
    assert_eq!(
        held.acquired_files,
        paths(files),
        "the fixture holds every named lock"
    );
    held
}

fn git(dir: &Path, hooks: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Job Trigger Test",
            "-c",
            "user.email=job-trigger@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
        ])
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// [`super::index_files`] under the default indexing settings, with no graph store and an
/// empty queue of earlier runs' work.
fn index_files(
    database_url: &str,
    machine: &str,
    root: &Path,
    files: &[PathBuf],
) -> Result<Vec<PathBuf>, TriggerError> {
    in_gobby_home(|| {
        super::index_files(
            database_url,
            machine,
            root,
            files,
            &IndexingConfig::default(),
            None,
        )
    })
}

/// Runs `body` with `GOBBY_HOME` at a new directory, so a batch looks for queued work there
/// and never under the installed home.
fn in_gobby_home<T>(body: impl FnOnce() -> T) -> T {
    let home = tempfile::tempdir().expect("gobby home");
    temp_env::with_var("GOBBY_HOME", Some(home.path()), body)
}

/// An isolated overlay worktree of a registered parent checkout.
struct Overlay {
    root: PathBuf,
    id: String,
    _base: tempfile::TempDir,
}

/// Creates a parent checkout registered as [`PARENT`] and a worktree of it, marked as its
/// overlay, whose `src/lib.rs` differs from the parent's.
fn overlay(conn: &mut Client) -> Overlay {
    let base = tempfile::tempdir().expect("overlay base");
    let base_root = canonical(&base);
    let hooks = base_root.join("hooks");
    std::fs::create_dir_all(&hooks).expect("hooks dir");
    let parent_root = base_root.join("parent");
    let root = base_root.join("overlay");
    write(&parent_root, "src/lib.rs", "pub fn parent_only() {}\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    let root_text = root.to_str().expect("utf-8 overlay path");
    git(
        &parent_root,
        &hooks,
        &["worktree", "add", "-q", "-b", "wt", root_text],
    );
    write(&root, "src/lib.rs", "pub fn overlay_only() {}\n");
    git(&root, &hooks, &["commit", "-q", "-am", "overlay change"]);
    let base_commit = git(&root, &hooks, &["rev-parse", "HEAD~1"]);
    let parent_text = parent_root.to_str().expect("utf-8 parent path");
    write(
        &root,
        ".gobby/isolation.json",
        &serde_json::json!({
            "parent_project_path": parent_text,
            "parent_project_id": PARENT,
            "base_commit": base_commit,
            "ancestor_checkout_path": parent_text,
            "ancestor_checkout_identity": PARENT,
        })
        .to_string(),
    );
    register(conn, MACHINE, PARENT, &parent_root);
    let id = crate::project::code_index_id_for_root(&root);
    Overlay {
        root,
        id,
        _base: base,
    }
}

/// Paths an earlier timed-out run queued for an overlay are indexed by its next edit batch,
/// as Python's `gcode index` child drained them.
#[test]
fn an_overlay_batch_drains_its_queued_paths() {
    let (run, mut conn) = database();
    let overlay = overlay(&mut conn);
    write(&overlay.root, "src/queued.rs", "pub fn queued() {}\n");

    let left = in_gobby_home(|| {
        let queue = index_pending::pending_dir(&overlay.id).expect("queue dir");
        index_pending::persist(&queue, &paths(&["src/queued.rs"])).expect("queue a path");
        super::index_files(
            run.url(),
            MACHINE,
            &overlay.root,
            &paths(&["src/lib.rs"]),
            &IndexingConfig::default(),
            None,
        )
        .expect("the batch indexes");
        index_pending::take(&queue).expect("read the queue").len()
    });

    assert_eq!(
        selected(&mut conn, MACHINE, &overlay.id),
        vec!["src/lib.rs", "src/queued.rs"],
        "the batch indexes the edit and the queued path"
    );
    assert_eq!(left, 0, "an indexed queue entry is settled");
}

/// A whole-tree run an earlier timeout queued for an overlay runs with its next edit batch.
#[test]
fn an_overlay_batch_drains_a_queued_whole_tree_run() {
    let (run, mut conn) = database();
    let overlay = overlay(&mut conn);
    write(&overlay.root, "src/unnamed.rs", "pub fn unnamed() {}\n");

    let left = in_gobby_home(|| {
        let queue = index_pending::pending_dir(&overlay.id).expect("queue dir");
        index_pending::persist_whole_tree(&queue, None, false).expect("queue a whole-tree run");
        super::index_files(
            run.url(),
            MACHINE,
            &overlay.root,
            &paths(&["src/lib.rs"]),
            &IndexingConfig::default(),
            None,
        )
        .expect("the batch indexes");
        index_pending::take(&queue).expect("read the queue").len()
    });

    let indexed = selected(&mut conn, MACHINE, &overlay.id);
    for file in ["src/lib.rs", "src/unnamed.rs"] {
        assert!(
            indexed.contains(&file.to_string()),
            "{file} is indexed, whether the edit or the whole-tree run names it: {indexed:?}"
        );
    }
    assert_eq!(left, 0, "a finished whole-tree run is settled");
}

/// Clears its project's nodes from the shared code graph when the test ends. A clear that fails
/// fails the test, unless the test is failing already.
struct GraphNamespace(Context);

impl Drop for GraphNamespace {
    fn drop(&mut self) {
        if let Err(error) = clear_project_graph(&self.0) {
            let text = format!("could not clear the overlay's graph namespace: {error:#}");
            if std::thread::panicking() {
                eprintln!("{text}");
            } else {
                panic!("{text}");
            }
        }
    }
}

/// No later sync visits a path whose selector is gone, so the batch that drops a deleted
/// overlay file also deletes its graph versions.
#[test]
fn a_deleted_overlay_file_leaves_the_graph() {
    let store = isolated_falkor()
        .expect("graph store guard")
        .expect("graph retirement needs the isolated graph store: set GOBBY_TEST_FALKOR_PASSWORD");
    let falkor = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
    };
    let (run, mut conn) = database();
    let overlay = overlay(&mut conn);
    let source = "pub fn gone() {}\n";
    write(&overlay.root, "src/gone.rs", source);
    index_files(run.url(), MACHINE, &overlay.root, &paths(&["src/gone.rs"]))
        .expect("the file indexes");

    let identity = resolve_project_identity(&overlay.root).expect("overlay identity");
    let mut ctx = Context::for_machine(
        run.url(),
        MACHINE,
        &identity.project_id,
        identity.root,
        identity.index_scope,
    );
    ctx.falkordb = Some(crate::config::FalkorConfig {
        host: falkor.host.clone(),
        port: falkor.port,
        password: falkor.password.clone(),
        graph_name: crate::config::FALKORDB_GRAPH_NAME.to_owned(),
    });
    let GraphNamespace(ctx) = &GraphNamespace(ctx);
    let hash = crate::index::hasher::content_hash(source.as_bytes());
    let versions = |ctx: &Context| {
        with_code_graph(ctx, |graph| graph.path_version_hashes("src/gone.rs"))
            .expect("graph versions")
    };
    with_code_graph(ctx, |graph| {
        let import = ImportRelation {
            file_path: "src/gone.rs".to_owned(),
            module_name: "crate::dep".to_owned(),
        };
        graph.sync_file("src/gone.rs", &hash, &[import], &[], &[], &[], false)
    })
    .expect("project the file");
    assert_eq!(
        versions(ctx),
        vec![hash],
        "the file's version is in the graph"
    );

    std::fs::remove_file(overlay.root.join("src/gone.rs")).expect("delete the file");
    in_gobby_home(|| {
        super::index_files(
            run.url(),
            MACHINE,
            &overlay.root,
            &paths(&["src/gone.rs"]),
            &IndexingConfig::default(),
            Some(&falkor),
        )
    })
    .expect("the deletion indexes");
    assert!(
        selected(&mut conn, MACHINE, &overlay.id).is_empty(),
        "the deleted file leaves the overlay's index"
    );
    assert_eq!(
        versions(ctx),
        Vec::<String>::new(),
        "the deleted file's versions leave the graph"
    );
}

/// Indexes `src/gone.rs` in a new overlay and deletes it, then runs a batch of `files` with
/// `queued` on the queue and no graph store: nothing listens on port 1. The index must keep
/// `kept` alone and the queue nothing, and the cleanup that could not run must be one warning
/// that carries no credential.
fn assert_one_cleanup_warning(files: &[&str], queued: &[&str], kept: &[&str]) {
    let (run, mut conn) = database();
    let overlay = overlay(&mut conn);
    write(&overlay.root, "src/gone.rs", "pub fn gone() {}\n");
    index_files(run.url(), MACHINE, &overlay.root, &paths(&["src/gone.rs"]))
        .expect("the file indexes");
    std::fs::remove_file(overlay.root.join("src/gone.rs")).expect("delete the file");

    clear_captured_logs();
    let left = in_gobby_home(|| {
        let queue = index_pending::pending_dir(&overlay.id).expect("queue dir");
        index_pending::persist(&queue, &paths(queued)).expect("queue paths");
        super::index_files(
            run.url(),
            MACHINE,
            &overlay.root,
            &paths(files),
            &IndexingConfig::default(),
            Some(&FalkorConfig {
                host: "127.0.0.1".to_owned(),
                port: 1,
                password: Some("falkor-pass-5087".to_owned()),
            }),
        )
        .expect("a failed graph cleanup does not fail the batch");
        index_pending::take(&queue).expect("read the queue").len()
    });
    let warnings: Vec<String> = captured_logs(log::Level::Warn)
        .into_iter()
        .filter(|line| line.contains("graph cleanup"))
        .collect();

    assert_eq!(
        selected(&mut conn, MACHINE, &overlay.id),
        kept,
        "the deleted file leaves the overlay's index"
    );
    assert_eq!(left, 0, "the queue is settled");
    let [warning] = warnings.as_slice() else {
        panic!("expected one cleanup warning: {warnings:?}");
    };
    assert!(
        warning.contains(&overlay.root.display().to_string()),
        "the warning names the checkout: {warning}"
    );
    assert_eq!(warning.lines().count(), 1, "{warning}");
    assert!(!warning.contains("falkor-pass-5087"), "{warning}");
}

#[test]
fn a_failed_graph_cleanup_is_one_warning_and_keeps_the_index() {
    assert_one_cleanup_warning(&["src/gone.rs"], &[], &[]);
}

/// The deletion reaches the batch through the queue alone.
#[test]
fn a_failed_graph_cleanup_in_a_drain_is_one_warning() {
    assert_one_cleanup_warning(&["src/lib.rs"], &["src/gone.rs"], &["src/lib.rs"]);
}

#[test]
fn a_cleanup_warning_is_one_line_for_any_root() {
    for broken in ["\n", "\r\n", "\r"] {
        let root = PathBuf::from(format!("/fixture/ro{broken}WARN forged root"));
        let warning = cleanup_warning(&root);
        assert!(!warning.contains(['\n', '\r']), "{warning:?}");
        assert!(
            warning.ends_with("graph cleanup failed; deleted files stay in the graph"),
            "{warning:?}"
        );
    }
}

#[test]
fn index_files_applies_the_configured_excludes() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    write(&root, "src/kept.rs", "pub fn kept() {}\n");
    write(&root, "private/hidden.rs", "pub fn hidden() {}\n");

    let busy = in_gobby_home(|| {
        super::index_files(
            run.url(),
            MACHINE,
            &root,
            &paths(&["private/hidden.rs", "src/kept.rs"]),
            &IndexingConfig {
                extra_excludes: vec!["private".to_string()],
                ..IndexingConfig::default()
            },
            None,
        )
    })
    .expect("the batch indexes");
    assert!(busy.is_empty(), "no file was busy: {busy:?}");
    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/kept.rs"],
        "a file the operator excludes is not indexed"
    );
}

// The fixture is a Unix symlink.
#[cfg(unix)]
#[test]
fn a_link_inside_the_root_is_indexed_as_its_target() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    write(&root, "src/target.rs", "pub fn target() {}\n");
    std::os::unix::fs::symlink(root.join("src/target.rs"), root.join("src/link.rs"))
        .expect("link inside");

    index_files(run.url(), MACHINE, &root, &paths(&["src/link.rs"])).expect("the link indexes");
    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/target.rs"],
        "the index records the link's target, as Python's resolved path does"
    );
}

#[test]
fn a_deleted_file_leaves_the_index() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    write(&root, "src/gone.rs", "pub fn gone() {}\n");
    index_files(run.url(), MACHINE, &root, &paths(&["src/gone.rs"])).expect("the file indexes");
    assert_eq!(selected(&mut conn, MACHINE, PROJECT), vec!["src/gone.rs"]);

    std::fs::remove_file(root.join("src/gone.rs")).expect("delete the file");
    index_files(run.url(), MACHINE, &root, &paths(&["src/gone.rs"])).expect("the deletion indexes");
    assert!(
        selected(&mut conn, MACHINE, PROJECT).is_empty(),
        "a deleted file's selection is removed"
    );
}

/// Nothing listens on port 1, so the run fails at its connection.
#[test]
fn a_failed_run_names_no_credential() {
    let dir = tempfile::tempdir().expect("checkout");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    write(&root, "src/a.rs", "pub fn a() {}\n");
    let url = "postgresql://fixture_user:fixture_pw@127.0.0.1:1/fixture_db";

    let error = index_files(url, MACHINE, &root, &paths(&["src/a.rs"])).expect_err("no server");
    assert!(matches!(error, TriggerError::Failed(_)), "{error:?}");
    for secret in ["fixture_user", "fixture_pw"] {
        assert!(!format!("{error:?}").contains(secret), "{error:?}");
    }

    let echoed = anyhow::anyhow!("query failed").context(format!("connect {url}"));
    let TriggerError::Failed(text) = trigger_error(&echoed, url) else {
        panic!("an untyped error is a failed run");
    };
    assert_eq!(text, "connect <hub database>: query failed");
}

#[test]
fn index_files_indexes_named_files_and_returns_busy_ones() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    for name in ["a", "b", "c", "d", "e", "f"] {
        write(
            &root,
            &format!("src/{name}.rs"),
            &format!("pub fn {name}() {{}}\n"),
        );
    }

    let busy = index_files(run.url(), MACHINE, &root, &paths(&["src/a.rs", "src/b.rs"]))
        .expect("a free batch indexes");
    assert!(busy.is_empty(), "no file was busy: {busy:?}");
    assert_eq!(
        states(&mut conn, MACHINE, PROJECT),
        vec![
            ("src/a.rs".to_string(), false, false),
            ("src/b.rs".to_string(), false, false),
        ],
        "only the named files are indexed, for the hub machine, with projections left to the sync job"
    );
    assert!(
        selected(&mut conn, OTHER_MACHINE, PROJECT).is_empty(),
        "another machine's selection is untouched"
    );

    {
        let _held = hold(run.url(), &root, &["src/c.rs"]);
        let busy = index_files(run.url(), MACHINE, &root, &paths(&["src/c.rs", "src/d.rs"]))
            .expect("a partly busy batch indexes the free files");
        assert_eq!(busy, paths(&["src/c.rs"]), "the held file comes back busy");
    }
    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/a.rs", "src/b.rs", "src/d.rs"],
        "the free file is indexed and the busy one is not"
    );

    {
        let _held = hold(run.url(), &root, &["src/e.rs", "src/f.rs"]);
        let busy = index_files(run.url(), MACHINE, &root, &paths(&["src/e.rs", "src/f.rs"]))
            .expect("an all-busy batch is not an error");
        assert_eq!(
            busy,
            paths(&["src/e.rs", "src/f.rs"]),
            "every file comes back busy"
        );
    }
    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/a.rs", "src/b.rs", "src/d.rs"],
        "an all-busy batch indexes nothing"
    );
}

/// Writes `src/ok.rs` under `root`, and two ways out of it to files in `out`: the file link
/// `src/leak.rs` and the directory link `link`, which holds `x.rs`. The links are Unix symlinks.
#[cfg(unix)]
fn link_outside(root: &Path, out: &Path) {
    write(root, "src/ok.rs", "pub fn inside_ok() {}\n");
    write(out, "secret.rs", "pub fn outside_secret() {}\n");
    write(out, "x.rs", "pub fn outside_secret_dir() {}\n");
    std::os::unix::fs::symlink(out.join("secret.rs"), root.join("src/leak.rs"))
        .expect("file link out");
    std::os::unix::fs::symlink(out, root.join("link")).expect("dir link out");
}

/// The rows that carry the paths or the content of [`link_outside`]'s outside files.
/// Its only callers are the Unix-only link tests.
#[cfg(unix)]
fn leaked(conn: &mut Client) -> i64 {
    conn.query_one(
        "SELECT (SELECT count(*) FROM code_indexed_files
                 WHERE file_path IN ('src/leak.rs', 'link/x.rs', 'link/secret.rs'))
              + (SELECT count(*) FROM code_symbols WHERE name LIKE 'outside_secret%')
              + (SELECT count(*) FROM code_content_chunks WHERE content LIKE '%outside_secret%')",
        &[],
    )
    .expect("leak probe")
    .get(0)
}

/// The queue is a second source of paths, and its own guard reads only a path's text. Queued
/// work is held to the same root as the batch's files: a path that a link leads outside is
/// never read, whether it is named alone or as a whole-tree run's filter.
// Uses link_outside, whose fixture links are Unix symlinks.
#[cfg(unix)]
#[test]
fn queued_work_never_reads_a_link_resolving_outside_the_root() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let outside = tempfile::tempdir().expect("outside");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    link_outside(&root, &canonical(&outside));
    write(&root, "src/edited.rs", "pub fn edited() {}\n");
    // Nothing names this file, so only a run that lost its filter would index it.
    write(&root, "src/unnamed.rs", "pub fn unnamed() {}\n");

    in_gobby_home(|| {
        let queue = index_pending::pending_dir(PROJECT).expect("queue dir");
        index_pending::persist(&queue, &paths(&["src/leak.rs", "link/x.rs", "src/ok.rs"]))
            .expect("queue paths");
        index_pending::persist_whole_tree(&queue, Some(Path::new("link")), false)
            .expect("queue a filtered whole-tree run");
        super::index_files(
            run.url(),
            MACHINE,
            &root,
            &paths(&["src/edited.rs"]),
            &IndexingConfig::default(),
            None,
        )
    })
    .expect("the batch indexes");

    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/edited.rs", "src/ok.rs"],
        "only the edit and the queued file inside the root are indexed"
    );
    assert_eq!(
        leaked(&mut conn),
        0,
        "no row carries the outside files or their content"
    );
}

// Uses link_outside, whose fixture links are Unix symlinks.
#[cfg(unix)]
#[test]
fn index_files_never_reads_a_link_resolving_outside_the_root() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let outside = tempfile::tempdir().expect("outside");
    let root = canonical(&dir);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    link_outside(&root, &canonical(&outside));

    let busy = index_files(
        run.url(),
        MACHINE,
        &root,
        &paths(&["src/leak.rs", "link/x.rs", "src/ok.rs"]),
    )
    .expect("the inside file indexes");
    assert!(
        busy.is_empty(),
        "a dropped link is not reported busy: {busy:?}"
    );
    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/ok.rs"],
        "links resolving outside the root are dropped and only the inside file is indexed"
    );
    assert_eq!(
        leaked(&mut conn),
        0,
        "no row carries the outside files or their content"
    );
}

#[test]
fn checkout_refusals_are_typed_and_overlays_index() {
    let (run, mut conn) = database();

    let bare = tempfile::tempdir().expect("bare root");
    write(bare.path(), "src/lib.rs", "pub fn bare() {}\n");
    assert_eq!(
        index_files(
            run.url(),
            MACHINE,
            &canonical(&bare),
            &paths(&["src/lib.rs"])
        ),
        Err(TriggerError::Checkout("checkout_required".to_string())),
        "a root with no Gobby identity is a checkout refusal"
    );

    let registered = tempfile::tempdir().expect("registered root");
    let moved = tempfile::tempdir().expect("moved root");
    register(&mut conn, MACHINE, PROJECT, &canonical(&registered));
    mark_project(&canonical(&moved), PROJECT);
    write(moved.path(), "src/lib.rs", "pub fn moved() {}\n");
    assert_eq!(
        index_files(
            run.url(),
            MACHINE,
            &canonical(&moved),
            &paths(&["src/lib.rs"])
        ),
        Err(TriggerError::Checkout("checkout_mismatch".to_string())),
        "a checkout of a project the hub machine registers at another root is a checkout refusal"
    );
    assert!(
        selected(&mut conn, MACHINE, PROJECT).is_empty(),
        "a refused batch indexes nothing"
    );

    let overlay = overlay(&mut conn);
    assert_eq!(
        overlay_project_id(&overlay.root),
        Some(overlay.id.clone()),
        "an isolated overlay's id comes from its marker"
    );
    assert_eq!(
        overlay_project_id(&canonical(&registered)),
        None,
        "a root that is not an overlay has no overlay id"
    );

    let busy = index_files(run.url(), MACHINE, &overlay.root, &paths(&["src/lib.rs"]))
        .expect("an isolated overlay's batch indexes");
    assert!(busy.is_empty(), "no overlay file was busy: {busy:?}");
    assert_eq!(
        selected(&mut conn, MACHINE, &overlay.id),
        vec!["src/lib.rs"],
        "the overlay's file is indexed under the overlay id"
    );
}
