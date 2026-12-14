//! Hub-local link resolution on real temp files: long chains resolve as CPython 3.14.3's
//! non-strict `Path.resolve` does, and a link loop or a component that cannot be read is an
//! unavailable checkout read whose every caller stays cautious, where Python kept the name
//! literally.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use gobby_workflows::normalize::tool_probes::tool_call;
use serde_json::{Map, Value, json};

/// Lane-local waiver for a hub-local link loop read as unavailable.
const LOOP_WAIVER: &str = "checkout.hub-link-loop";
/// The refusal a hub-local link loop raises, with its machine id left out.
const LINK_LOOP: &str = "Read(Unavailable(CheckoutReadUnavailable { code: LinkLoop,";
const SCOPE_KEYS: [&str; 4] = [
    "canonical_repo_mutation",
    "canonical_repo_mutation_scope_unknown",
    "canonical_git_operation_roots",
    "raised",
];

/// A temp tree whose root is canonical, so only the links a row builds resolve.
struct Tree {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("link tree directory");
        let base = fs::canonicalize(temp.path()).expect("canonical link tree");
        Self { _temp: temp, base }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.base.join(relative)
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let path = self.path(relative);
        fs::create_dir_all(&path).expect("create directory");
        path
    }

    fn file(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent directory");
        }
        fs::write(&path, text).expect("write file");
        path
    }

    fn checkout(&self, relative: &str) -> PathBuf {
        let path = self.dir(relative);
        let status = Command::new("git")
            .args(["init", "-q"])
            .arg(&path)
            .status()
            .expect("run git init");
        assert!(status.success(), "git init {}", path.display());
        path
    }

    /// The current project: a checkout holding `.gobby/project.json`.
    fn project(&self) -> PathBuf {
        let project = self.checkout("project");
        self.file("project/.gobby/project.json", "{}");
        project
    }

    fn link(&self, relative: &str, target: &Path) -> PathBuf {
        let path = self.path(relative);
        symlink(target, &path).expect("create link");
        path
    }

    /// Two links naming each other; the first is returned.
    fn link_loop(&self, first: &str, second: &str) -> PathBuf {
        let (first, second) = (self.path(first), self.path(second));
        symlink(&second, &first).expect("create loop link");
        symlink(&first, &second).expect("create loop link");
        first
    }

    /// `count` links, each naming the one before; the first names `target`.
    fn chain(&self, prefix: &str, target: &Path, count: usize) -> PathBuf {
        (0..count).fold(target.to_path_buf(), |previous, index| {
            self.link(&format!("{prefix}{index}"), &previous)
        })
    }
}

fn text(path: &Path) -> String {
    path.to_str().expect("UTF-8 temp path").to_owned()
}

fn write_event(target: &Path, cwd: &Path, project_path: Option<&Path>) -> Value {
    let mut event = json!({
        "tool_name": "Write",
        "tool_input": {"file_path": text(target), "content": "x"},
        "cwd": text(cwd),
    });
    if let Some(project_path) = project_path {
        event["project_path"] = Value::String(text(project_path));
    }
    event
}

fn bash_event(command: &str, project: &Path) -> Value {
    json!({
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "cwd": text(project),
        "project_path": text(project),
    })
}

fn mutation(touches: bool) -> Value {
    json!({"canonical_repo_mutation": touches})
}

fn unknown_scope() -> Value {
    json!({"canonical_repo_mutation": true, "canonical_repo_mutation_scope_unknown": true})
}

/// The scope fields hub-local `normalize_tool_fields` gives `event`, or its refusal.
fn scope(event: Value) -> Value {
    let observed = tool_call(&json!({
        "entry": "gobby.hooks._normalization_tools.normalize_tool_fields",
        "input": {"args": [event], "kwargs": {}},
    }));
    let value = &observed["value"];
    let fields = value.get("result").unwrap_or(value);
    let scope: Map<String, Value> = SCOPE_KEYS
        .iter()
        .filter_map(|key| {
            fields
                .get(*key)
                .map(|field| ((*key).to_owned(), field.clone()))
        })
        .collect();
    Value::Object(scope)
}

/// Whether `actual` is `expected`; an expected refusal is matched on its prefix.
fn agrees(actual: &Value, expected: &Value) -> bool {
    match expected["raised"].as_str() {
        Some(prefix) => {
            actual.as_object().is_some_and(|fields| fields.len() == 1)
                && actual["raised"]
                    .as_str()
                    .is_some_and(|raised| raised.starts_with(prefix))
        }
        None => actual == expected,
    }
}

/// (id, event, CPython 3.14.3's scope fields from a read-only probe, native scope fields)
type Row = (&'static str, Value, Value, Value);

/// Ids whose native scope differs from the row's; a row departing from Python cites the
/// loop waiver.
fn mismatches(rows: Vec<Row>) -> Vec<String> {
    let mut mismatches = Vec::new();
    for (id, event, python, native) in rows {
        if python != native {
            assert!(
                crate::matching::waiver_ids()
                    .iter()
                    .any(|known| known == LOOP_WAIVER),
                "{id}: missing lane waiver {LOOP_WAIVER}"
            );
        }
        let actual = scope(event);
        if !agrees(&actual, &native) {
            mismatches.push(format!("{id}: {actual}"));
        }
    }
    mismatches
}

/// A chain of 60 or 120 links resolves to its end, as Python resolves it, past the 40 the
/// resolver followed: into the project, or to the missing name a dangling chain ends on.
/// A dangling chain gets no help from the kernel's own resolution at any link.
#[test]
fn hub_link_chains_resolve_past_forty_links() {
    let tree = Tree::new();
    let project = tree.project();
    let other = tree.checkout("other");
    let row = |id, target: PathBuf, touches| {
        let event = write_event(&target, &project, Some(&project));
        (id, event, mutation(touches), mutation(touches))
    };
    let rows = vec![
        row(
            "chain-60",
            tree.chain("s", &project, 60).join("file.txt"),
            true,
        ),
        row(
            "chain-120",
            tree.chain("c", &project, 120).join("file.txt"),
            true,
        ),
        row(
            "dangling-60",
            tree.chain("t", &project.join("new60.txt"), 60),
            true,
        ),
        row(
            "dangling-120",
            tree.chain("d", &project.join("new.txt"), 120),
            true,
        ),
        // Controls: an ordinary link into the project, a missing file in another checkout.
        row(
            "ordinary-link",
            tree.link("plink", &project).join("file.txt"),
            true,
        ),
        row("other-missing", other.join("missing.txt"), false),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A write whose target, project root or cwd meets a link loop is an in-project mutation
/// of unknown scope. Python kept the looping name and read it as outside the project, or
/// inside it with a known scope.
#[test]
fn hub_link_loop_leaves_write_scope_unknown() {
    let tree = Tree::new();
    let project = tree.project();
    let outside = tree.link_loop("la", "lb");
    let inside = tree.link_loop("project/la", "project/lb");
    let target = project.join("file.txt");
    let rows = vec![
        (
            "target-outside",
            write_event(&outside.join("file.txt"), &project, Some(&project)),
            mutation(false),
            unknown_scope(),
        ),
        (
            "target-inside",
            write_event(&inside.join("file.txt"), &project, Some(&project)),
            mutation(true),
            unknown_scope(),
        ),
        (
            "project-path",
            write_event(&target, &project, Some(&outside)),
            mutation(false),
            unknown_scope(),
        ),
        (
            "cwd",
            write_event(&target, &outside, None),
            mutation(false),
            unknown_scope(),
        ),
        // Control: the project found from the cwd.
        (
            "cwd-project",
            write_event(&target, &project, None),
            mutation(true),
            mutation(true),
        ),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// SECURITY: a link loop in a `.git` marker, a `gitdir:` target or a `commondir`, on the
/// target's checkout or the project's, never reads as no checkout or as another
/// repository: the write's scope is unknown and it touches the project. Python read each
/// as an external path.
#[test]
fn hub_link_loop_in_git_metadata_never_reads_external() {
    let tree = Tree::new();
    let project = tree.project();
    tree.checkout("other");
    tree.dir("marker");
    tree.link_loop("marker/.git", "marker/.gitb");
    let gitdir_loop = tree.link_loop("gla", "glb");
    tree.file("gitdir/.git", &format!("gitdir: {}\n", text(&gitdir_loop)));
    let commondir_loop = tree.link_loop("cla", "clb");
    tree.file(
        "common/.git",
        &format!("gitdir: {}\n", text(&tree.path("common-gitdir"))),
    );
    tree.file(
        "common-gitdir/commondir",
        &format!("{}\n", text(&commondir_loop)),
    );
    let project_loop = tree.link_loop("pla", "plb");
    let linked_project = tree.dir("linked-project");
    tree.file(
        "linked-project/.git",
        &format!("gitdir: {}\n", text(&tree.path("lp-gitdir"))),
    );
    tree.file("lp-gitdir/commondir", &format!("{}\n", text(&project_loop)));
    let worktree = project.join(".git/worktrees/linked");
    tree.file("linked/.git", &format!("gitdir: {}\n", text(&worktree)));
    tree.file("project/.git/worktrees/linked/commondir", "../..\n");
    let row = |id, checkout: &str| {
        let event = write_event(
            &tree.path(checkout).join("file.txt"),
            &project,
            Some(&project),
        );
        (id, event, mutation(false), unknown_scope())
    };
    let rows = vec![
        row("marker", "marker"),
        row("gitdir-target", "gitdir"),
        row("commondir", "common"),
        (
            "project-commondir",
            write_event(
                &tree.path("other/file.txt"),
                &linked_project,
                Some(&linked_project),
            ),
            mutation(false),
            unknown_scope(),
        ),
        // Controls: a linked worktree of the project, a file in another checkout.
        (
            "linked-worktree",
            write_event(&tree.path("linked/file.txt"), &project, Some(&project)),
            mutation(true),
            mutation(true),
        ),
        (
            "other-checkout",
            write_event(&tree.path("other/file.txt"), &project, Some(&project)),
            mutation(false),
            mutation(false),
        ),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A Git command whose checkout probe meets a link loop is refused with LinkLoop, never
/// read as metadata without its operation roots; Python named the enclosing checkout.
/// `commit` makes no root probe and reads as before.
#[test]
fn hub_link_loop_refuses_git_root_probe() {
    let tree = Tree::new();
    let project = tree.project();
    let other = tree.checkout("other");
    let looping = tree.link_loop("other/la", "other/lb");
    let roots = json!({
        "canonical_repo_mutation": true,
        "canonical_git_operation_roots": [text(&other)],
    });
    let rows = vec![
        (
            "merge",
            bash_event(&format!("git -C {} merge x", text(&looping)), &project),
            roots.clone(),
            json!({"raised": LINK_LOOP}),
        ),
        // Controls: merge from the checkout itself, and commit through the loop.
        (
            "merge-checkout",
            bash_event(&format!("git -C {} merge x", text(&other)), &project),
            roots.clone(),
            roots,
        ),
        (
            "commit",
            bash_event(&format!("git -C {} commit -m x", text(&looping)), &project),
            json!({}),
            json!({}),
        ),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A uv project whose directory meets a link loop is unproven, so its lock write has an
/// unknown scope. Python proved `uv/la/..` by keeping the loop and dropping it at `..`.
#[test]
fn hub_link_loop_leaves_uv_project_unproven() {
    let tree = Tree::new();
    let project = tree.project();
    let uv = tree.dir("uv");
    tree.file(
        "uv/pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    let direct = tree.link_loop("ula", "ulb");
    let nested = tree.link_loop("uv/la", "uv/lb");
    let lock = |directory: String| bash_event(&format!("uv lock --project {directory}"), &project);
    let rows = vec![
        (
            "loop",
            lock(text(&direct)),
            unknown_scope(),
            unknown_scope(),
        ),
        (
            "loop-parent",
            lock(format!("{}/..", text(&nested))),
            mutation(false),
            unknown_scope(),
        ),
        // Control: the standalone project itself.
        ("project", lock(text(&uv)), mutation(false), mutation(false)),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn hub_uv_project_marker_link_loop_is_unproven() {
    let tree = Tree::new();
    let project = tree.project();
    tree.link_loop("project/pyproject.toml", "project/project-marker");
    for command in ["uv lock", "uv sync"] {
        assert_eq!(
            scope(bash_event(command, &project)),
            unknown_scope(),
            "{command}"
        );
    }
}

/// Restores a locked directory's mode so the temp tree can be removed.
struct Unlock(PathBuf);

impl Drop for Unlock {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

/// A regular file used as a directory component (ENOTDIR) keeps the name as spelled, as
/// Python does, with no refusal.
#[test]
fn hub_link_not_a_directory_keeps_the_literal_name() {
    let tree = Tree::new();
    let project = tree.project();
    let plain = tree.file("project/plain.txt", "x");
    let event = write_event(&plain.join("child.txt"), &project, Some(&project));
    let mismatches = mismatches(vec![("enotdir", event, mutation(true), mutation(true))]);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A component inside a directory that cannot be searched (EACCES) may be a link, so the
/// write is an in-project mutation of unknown scope, as through a loop. Python kept the
/// name and read a link into the project as outside it, which a later chmod can undo.
/// A runner the mode does not deny, such as root, cannot build the row and skips it.
#[test]
fn hub_link_unreadable_component_leaves_write_scope_unknown() {
    let tree = Tree::new();
    let project = tree.project();
    let locked = tree.dir("locked");
    tree.link("locked/inner", &project);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock directory");
    let _unlock = Unlock(locked.clone());
    if fs::read_dir(&locked).is_ok() {
        eprintln!("skipped: mode 000 does not deny this runner");
        return;
    }
    let event = write_event(
        &locked.join("inner").join("file.txt"),
        &project,
        Some(&project),
    );
    let mismatches = mismatches(vec![("eacces", event, mutation(false), unknown_scope())]);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A Bash command whose event cwd meets a link loop is refused with LinkLoop, whatever the
/// command; Python kept the looping cwd and read `git commit` and `ls` as plain executes.
#[test]
fn hub_link_loop_event_cwd_refuses_bash() {
    let tree = Tree::new();
    let project = tree.project();
    let looping = tree.link_loop("project/la", "project/lb");
    let event = |command: &str, cwd: &Path| {
        json!({
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "cwd": text(cwd),
        })
    };
    let refused = json!({"raised": LINK_LOOP});
    let rows = vec![
        (
            "commit",
            event("git commit -m x", &looping),
            json!({}),
            refused.clone(),
        ),
        ("ls", event("ls", &looping), json!({}), refused),
        // Controls: the same commands from the project itself.
        (
            "commit-project",
            event("git commit -m x", &project),
            json!({}),
            json!({}),
        ),
        ("ls-project", event("ls", &project), json!({}), json!({})),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A linked worktree `name` of `project`: its `.git` marker names
/// `project/.git/worktrees/name`, which is returned.
fn linked_worktree(tree: &Tree, name: &str) -> PathBuf {
    let gitdir = tree.dir(&format!("project/.git/worktrees/{name}"));
    tree.file(
        &format!("{name}/.git"),
        &format!("gitdir: {}\n", text(&gitdir)),
    );
    gitdir
}

fn lock(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).expect("lock file");
}

/// A write into a linked worktree of the project whose Git metadata cannot be read
/// reads as no shared repository; the row is an in-project mutation of unknown scope.
fn worktree_row(tree: &Tree, project: &Path, id: &'static str, worktree: &str) -> Row {
    let event = write_event(
        &tree.path(worktree).join("file.txt"),
        project,
        Some(project),
    );
    (id, event, mutation(false), unknown_scope())
}

/// SECURITY: a `commondir` that is itself a link loop never reads as absent, which would
/// make the worktree's own gitdir its common dir and the path another repository.
/// Malformed metadata keeps today's answer, as in Python: an absent or non-UTF-8
/// `commondir`, a marker with no `gitdir:` line and a dangling `.git` link.
#[test]
fn hub_git_metadata_loop_never_reads_as_another_repository() {
    let tree = Tree::new();
    let project = tree.project();
    linked_worktree(&tree, "w1");
    tree.link_loop(
        "project/.git/worktrees/w1/commondir",
        "project/.git/worktrees/w1/commondir-b",
    );
    linked_worktree(&tree, "w5");
    let utf8 = linked_worktree(&tree, "w6");
    fs::write(utf8.join("commondir"), b"\xff\xfe\n").expect("write commondir");
    tree.file("w7/.git", "not a gitdir line\n");
    tree.dir("w8");
    tree.link("w8/.git", &tree.path("missing-marker"));
    let readable = linked_worktree(&tree, "w9");
    fs::write(readable.join("commondir"), "../..\n").expect("write commondir");
    let control = |id, worktree: &str, touches| {
        let target = tree.path(worktree).join("file.txt");
        (
            id,
            write_event(&target, &project, Some(&project)),
            mutation(touches),
            mutation(touches),
        )
    };
    let rows = vec![
        worktree_row(&tree, &project, "commondir-loop", "w1"),
        // Controls.
        control("commondir-absent", "w5", false),
        control("commondir-bad-utf8", "w6", false),
        control("marker-no-gitdir", "w7", false),
        control("marker-dangling", "w8", false),
        control("linked-readable", "w9", true),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// SECURITY: Git metadata that cannot be read (mode 000) never reads as absent: a
/// `commondir`, a `.git` marker file, and a `.git` link to a gitdir file. Python read
/// each read error as no checkout or no commondir, so the path read as external. A runner
/// the mode does not deny, such as root, cannot build the rows and skips them.
#[test]
fn hub_git_metadata_unreadable_never_reads_as_another_repository() {
    let tree = Tree::new();
    let project = tree.project();
    let commondir = linked_worktree(&tree, "w2").join("commondir");
    fs::write(&commondir, "../..\n").expect("write commondir");
    let marker_gitdir = linked_worktree(&tree, "w3");
    fs::write(marker_gitdir.join("commondir"), "../..\n").expect("write commondir");
    let marker = tree.path("w3/.git");
    let link_gitdir = tree.dir("project/.git/worktrees/w4");
    fs::write(link_gitdir.join("commondir"), "../..\n").expect("write commondir");
    let target = tree.file("w4-marker", &format!("gitdir: {}\n", text(&link_gitdir)));
    tree.dir("w4");
    tree.link("w4/.git", &target);
    let locked = [commondir, marker, target];
    let _unlock: Vec<Unlock> = locked
        .iter()
        .map(|path| {
            lock(path);
            Unlock(path.clone())
        })
        .collect();
    if locked.iter().any(|path| fs::read(path).is_ok()) {
        eprintln!("skipped: mode 000 does not deny this runner");
        return;
    }
    let rows = vec![
        worktree_row(&tree, &project, "commondir-000", "w2"),
        worktree_row(&tree, &project, "marker-000", "w3"),
        worktree_row(&tree, &project, "marker-link-000", "w4"),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// SECURITY: a `.git` marker link whose chain is longer than the kernel's stat follows
/// (ELOOP) but resolves to a gitdir directory or gitdir file is unreadable metadata, never
/// no checkout. Python's stat met ELOOP and read the path as external. A chain within the
/// limit still classifies, and a dangling chain still reads as no checkout.
#[test]
fn hub_git_marker_past_the_link_limit_never_reads_as_no_checkout() {
    let tree = Tree::new();
    let project = tree.project();
    let marker_link = |name: &str, target: PathBuf| {
        tree.dir(name);
        tree.link(&format!("{name}/.git"), &target);
    };
    marker_link("m1", tree.chain("a", &project.join(".git"), 60));
    let gitdir = tree.dir("project/.git/worktrees/m2");
    fs::write(gitdir.join("commondir"), "../..\n").expect("write commondir");
    let marker = tree.file("m2-marker", &format!("gitdir: {}\n", text(&gitdir)));
    marker_link("m2", tree.chain("b", &marker, 60));
    marker_link("m3", tree.chain("c", &project.join(".git"), 20));
    marker_link("m4", tree.chain("d", &tree.path("missing-marker"), 60));
    let control = |id, worktree: &str, touches| {
        let target = tree.path(worktree).join("file.txt");
        (
            id,
            write_event(&target, &project, Some(&project)),
            mutation(touches),
            mutation(touches),
        )
    };
    let rows = vec![
        worktree_row(&tree, &project, "chain-60-gitdir", "m1"),
        worktree_row(&tree, &project, "chain-60-gitdir-file", "m2"),
        // Controls.
        control("chain-20-gitdir", "m3", true),
        control("chain-60-dangling", "m4", false),
    ];
    let mismatches = mismatches(rows);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
