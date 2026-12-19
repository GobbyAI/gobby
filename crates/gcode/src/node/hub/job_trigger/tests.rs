use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use uuid::Uuid;

use super::*;
use crate::config::{Context, ProjectIndexScope};
use crate::index_lock::{IndexLockPolicy, ProjectFileLockSet, lock_project_files};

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

/// [`super::index_files`] under the default indexing settings.
fn index_files(
    database_url: &str,
    machine: &str,
    root: &Path,
    files: &[PathBuf],
) -> Result<Vec<PathBuf>, TriggerError> {
    super::index_files(
        database_url,
        machine,
        root,
        files,
        &IndexingConfig::default(),
    )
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

    let busy = super::index_files(
        run.url(),
        MACHINE,
        &root,
        &paths(&["private/hidden.rs", "src/kept.rs"]),
        &IndexingConfig {
            extra_excludes: vec!["private".to_string()],
            ..IndexingConfig::default()
        },
    )
    .expect("the batch indexes");
    assert!(busy.is_empty(), "no file was busy: {busy:?}");
    assert_eq!(
        selected(&mut conn, MACHINE, PROJECT),
        vec!["src/kept.rs"],
        "a file the operator excludes is not indexed"
    );
}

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

#[test]
fn index_files_never_reads_a_link_resolving_outside_the_root() {
    let (run, mut conn) = database();
    let dir = tempfile::tempdir().expect("checkout");
    let outside = tempfile::tempdir().expect("outside");
    let root = canonical(&dir);
    let out = canonical(&outside);
    mark_project(&root, PROJECT);
    register(&mut conn, MACHINE, PROJECT, &root);
    write(&root, "src/ok.rs", "pub fn inside_ok() {}\n");
    write(&out, "secret.rs", "pub fn outside_secret() {}\n");
    write(&out, "x.rs", "pub fn outside_secret_dir() {}\n");
    std::os::unix::fs::symlink(out.join("secret.rs"), root.join("src/leak.rs"))
        .expect("file link out");
    std::os::unix::fs::symlink(&out, root.join("link")).expect("dir link out");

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
    let leaked: i64 = conn
        .query_one(
            "SELECT (SELECT count(*) FROM code_indexed_files
                     WHERE file_path IN ('src/leak.rs', 'link/x.rs'))
                  + (SELECT count(*) FROM code_symbols WHERE name LIKE 'outside_secret%')
                  + (SELECT count(*) FROM code_content_chunks WHERE content LIKE '%outside_secret%')",
            &[],
        )
        .expect("leak probe")
        .get(0);
    assert_eq!(
        leaked, 0,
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

    let base = tempfile::tempdir().expect("overlay base");
    let base_root = canonical(&base);
    let hooks = base_root.join("hooks");
    std::fs::create_dir_all(&hooks).expect("hooks dir");
    let parent_root = base_root.join("parent");
    let overlay_root = base_root.join("overlay");
    write(&parent_root, "src/lib.rs", "pub fn parent_only() {}\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent_root,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            overlay_root.to_str().expect("utf-8 overlay path"),
        ],
    );
    write(&overlay_root, "src/lib.rs", "pub fn overlay_only() {}\n");
    git(
        &overlay_root,
        &hooks,
        &["commit", "-q", "-am", "overlay change"],
    );
    let base_commit = git(&overlay_root, &hooks, &["rev-parse", "HEAD~1"]);
    let parent_text = parent_root.to_str().expect("utf-8 parent path");
    write(
        &overlay_root,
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
    register(&mut conn, MACHINE, PARENT, &parent_root);
    let overlay_id = crate::project::code_index_id_for_root(&overlay_root);

    assert_eq!(
        overlay_project_id(&overlay_root),
        Some(overlay_id.clone()),
        "an isolated overlay's id comes from its marker"
    );
    assert_eq!(
        overlay_project_id(&canonical(&registered)),
        None,
        "a root that is not an overlay has no overlay id"
    );

    let busy = index_files(run.url(), MACHINE, &overlay_root, &paths(&["src/lib.rs"]))
        .expect("an isolated overlay's batch indexes");
    assert!(busy.is_empty(), "no overlay file was busy: {busy:?}");
    assert_eq!(
        selected(&mut conn, MACHINE, &overlay_id),
        vec!["src/lib.rs"],
        "the overlay's file is indexed under the overlay id"
    );
}
