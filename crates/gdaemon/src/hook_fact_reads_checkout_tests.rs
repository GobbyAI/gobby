//! Which files of a real checkout changed, as the hook facts and the base-merge proof ask it.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Mutex;

use gobby_workflows::engine::CheckoutChanges;
use gobby_workflows::seams::{CheckoutFacts, NodeGitResult, PathFact, PathKind};

use super::*;

const FILE: &str = "tracked.txt";
const NODE_CHECKOUT: &str = "/fixture/node-checkout";

/// One question about a checkout; the first three and `Conflicted` go through `FactReads`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ask {
    Status,
    AgainstHead,
    Unstaged,
    MergeChanges,
    Conflicted,
    MergeConflicts,
}

use Ask::{AgainstHead, Conflicted, MergeChanges, MergeConflicts, Status, Unstaged};

const CHANGES: [Ask; 4] = [Status, AgainstHead, Unstaged, MergeChanges];

impl Ask {
    /// The same question in plain Git, which shows that a fixture program works.
    fn control(self) -> &'static [&'static str] {
        match self {
            Status | MergeChanges => &["status", "--porcelain"],
            AgainstHead => &["diff", "HEAD", "--name-only"],
            Unstaged => &["diff", "--name-only"],
            Conflicted | MergeConflicts => &["diff", "--name-only", "--diff-filter=U"],
        }
    }
}

/// The answer for `paths`, with each NUL shown as `|`. The base-merge proof only reads whether
/// its output is empty, so any output of that question is `changed`.
async fn ask<B: NodeCheckoutBackend + Send + 'static>(
    reads: &HookFactReads<B>,
    cwd: &str,
    ask: Ask,
    paths: &[&str],
) -> Result<String> {
    let checkout = async |conflicts: bool| {
        let deadline = Instant::now() + BUDGET;
        reads
            .with_checkout(cwd.to_owned(), deadline, move |checkout, cwd| {
                if conflicts {
                    checkout.conflicted_paths(Path::new(cwd), BUDGET)
                } else {
                    checkout.tracked_changes(Path::new(cwd), BUDGET)
                }
            })
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))
    };
    let output = match ask {
        Status => {
            reads
                .changed_paths(cwd, CheckoutChanges::Status(paths))
                .await?
        }
        AgainstHead => {
            reads
                .changed_paths(cwd, CheckoutChanges::AgainstHead)
                .await?
        }
        Unstaged => {
            reads
                .changed_paths(cwd, CheckoutChanges::Unstaged(paths))
                .await?
        }
        Conflicted => reads.conflicted_paths(cwd).await?,
        MergeChanges => checkout(false).await??,
        MergeConflicts => checkout(true).await??,
    };
    if output.status != GitExit::Code(0) {
        return Ok(format!("{:?}", output.status));
    }
    if ask == MergeChanges && !output.stdout.trim_ascii().is_empty() {
        return Ok("changed".into());
    }
    Ok(String::from_utf8(output.stdout)?.replace('\0', "|"))
}

fn local_reads() -> Result<HookFactReads<UnreachableNode>> {
    Ok(host(
        pool("postgresql://test@127.0.0.1:1/test")?,
        EpochScope::Local,
        Instant::now() + BUDGET * 3,
    ))
}

/// Git with no configuration but the repository's own.
fn plain_git(cwd: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()?)
}

fn git(cwd: &Path, args: &[&str]) -> Result<()> {
    let output = plain_git(cwd, args)?;
    anyhow::ensure!(output.status.success(), "{args:?}: {output:?}");
    Ok(())
}

/// A repository with `FILE` committed, beside the programs its configuration can name. Each
/// program appends its name to one marker file.
struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("checkout");
        new_repository(&root)?;
        fs::create_dir(base.join("programs"))?;
        Ok(Self {
            _temp: temp,
            base,
            root,
        })
    }

    /// A fixture whose checkout holds the repository `sub` as a submodule.
    fn with_submodule() -> Result<(Self, PathBuf)> {
        let fixture = Self::new()?;
        let sub = fixture.root.join("sub");
        new_repository(&sub)?;
        git(&fixture.root, &["add", "sub"])?;
        git(&fixture.root, &["commit", "--quiet", "-m", "sub"])?;
        Ok((fixture, sub))
    }

    fn program(&self, name: &str, body: &str) -> Result<String> {
        let path = self.base.join("programs").join(name);
        let marker = self.base.join("marker");
        let script = format!("#!/bin/sh\necho {name} >> '{}'\n{body}\n", marker.display());
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Configures a clean filter and a file monitor in `repository`.
    fn configure_programs(&self, repository: &Path) -> Result<()> {
        let filter = self.program("filter", "exec cat")?;
        let monitor = self.program("monitor", r"printf 'token\0/\0'")?;
        fs::write(
            repository.join(".git/info/attributes"),
            "*.txt filter=fixture\n",
        )?;
        git(repository, &["config", "filter.fixture.clean", &filter])?;
        git(repository, &["config", "core.fsmonitor", &monitor])
    }

    /// The programs that ran since the last call.
    fn take_runs(&self) -> Result<String> {
        let marker = self.base.join("marker");
        let runs = if marker.exists() {
            fs::read_to_string(&marker)?
        } else {
            String::new()
        };
        fs::write(&marker, "")?;
        Ok(runs)
    }

    /// Asks plain Git, and returns the fixture programs it ran.
    fn control(&self, ask: Ask) -> Result<String> {
        self.take_runs()?;
        git(&self.root, ask.control())?;
        self.take_runs()
    }

    /// Makes the index's stat data for `FILE` stale without changing its content.
    fn age_file(&self, seconds: u64) -> Result<()> {
        let time = std::time::UNIX_EPOCH + Duration::from_secs(seconds);
        fs::File::options()
            .write(true)
            .open(self.root.join(FILE))?
            .set_modified(time)?;
        Ok(())
    }

    async fn ask(&self, question: Ask, paths: &[&str]) -> Result<String> {
        let cwd = self.root.to_string_lossy();
        ask(&local_reads()?, &cwd, question, paths).await
    }

    /// The answers to every question of `CHANGES`; only the status question names `path`.
    async fn changes(&self, path: &str) -> Result<[String; 4]> {
        Ok([
            self.ask(Status, &[path]).await?,
            self.ask(AgainstHead, &[]).await?,
            self.ask(Unstaged, &[]).await?,
            self.ask(MergeChanges, &[]).await?,
        ])
    }
}

fn new_repository(root: &Path) -> Result<()> {
    fs::create_dir(root)?;
    git(root, &["init", "--quiet", "-b", "main"])?;
    commit(root, "one\n")
}

fn commit(root: &Path, text: &str) -> Result<()> {
    fs::write(root.join(FILE), text)?;
    git(root, &["add", FILE])?;
    git(root, &["commit", "--quiet", "-m", "fixture"])
}

#[tokio::test]
async fn changed_paths_are_answered_without_the_checkouts_programs() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.configure_programs(&fixture.root)?;
    fs::write(fixture.root.join(FILE), "two\n")?;
    let runs = fixture.control(Status)?;
    assert!(
        runs.contains("monitor"),
        "the fixture monitor works: {runs}"
    );

    let mut answers = Vec::new();
    for question in CHANGES {
        let runs = fixture.control(question)?;
        assert!(runs.contains("filter"), "{question:?}: {runs}");
        let answer = fixture.ask(question, &[FILE]).await?;
        answers.push((question, answer, fixture.take_runs()?));
    }
    let expected = [
        (Status, " M tracked.txt|"),
        (AgainstHead, "tracked.txt|"),
        (Unstaged, "tracked.txt|"),
        (MergeChanges, "changed"),
    ]
    .map(|(question, answer)| (question, answer.to_owned(), String::new()));
    assert_eq!(answers, expected);
    Ok(())
}

#[tokio::test]
async fn conflicted_paths_are_answered_without_the_checkouts_programs() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.root;
    git(root, &["checkout", "--quiet", "-b", "topic"])?;
    commit(root, "two\n")?;
    git(root, &["checkout", "--quiet", "main"])?;
    commit(root, "six\n")?;
    let merge = plain_git(root, &["merge", "topic"])?;
    assert_eq!(merge.status.code(), Some(1), "{merge:?}");
    fixture.configure_programs(root)?;
    let runs = fixture.control(Status)?;
    assert!(
        runs.contains("monitor"),
        "the fixture monitor works: {runs}"
    );

    let mut answers = Vec::new();
    for question in [Conflicted, MergeConflicts] {
        let runs = fixture.control(question)?;
        assert!(runs.contains("filter"), "{question:?}: {runs}");
        let answer = fixture.ask(question, &[]).await?;
        answers.push((question, answer, fixture.take_runs()?));
    }
    let expected = [Conflicted, MergeConflicts]
        .map(|question| (question, "tracked.txt|".to_owned(), String::new()));
    assert_eq!(answers, expected);
    Ok(())
}

#[tokio::test]
async fn changed_paths_leave_a_stale_index_alone() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.program("post-index-change", "")?;
    let hooks = fixture.base.join("programs");
    git(
        &fixture.root,
        &["config", "core.hooksPath", &hooks.to_string_lossy()],
    )?;

    let mut answers = Vec::new();
    for (step, question) in (0..).zip(CHANGES) {
        fixture.age_file(1_500_000_000 + step * 2)?;
        assert_ne!(fixture.control(question)?, "", "{question:?}: the hook");
        fixture.age_file(1_500_000_001 + step * 2)?;
        let answer = fixture.ask(question, &[FILE]).await?;
        answers.push((question, answer, fixture.take_runs()?));
    }
    let expected = CHANGES.map(|question| (question, String::new(), String::new()));
    assert_eq!(answers, expected);
    Ok(())
}

#[tokio::test]
async fn edits_inside_a_submodule_are_neither_read_nor_reported() -> Result<()> {
    let (fixture, sub) = Fixture::with_submodule()?;
    fixture.configure_programs(&sub)?;
    fs::write(sub.join(FILE), "two\n")?;
    let runs = fixture.control(Status)?;
    assert!(
        runs.contains("monitor"),
        "the submodule monitor works: {runs}"
    );

    let mut answers = Vec::new();
    for question in CHANGES {
        let runs = fixture.control(question)?;
        assert!(runs.contains("filter"), "{question:?}: {runs}");
        let answer = fixture.ask(question, &["sub"]).await?;
        answers.push((question, answer, fixture.take_runs()?));
    }
    let expected = CHANGES.map(|question| (question, String::new(), String::new()));
    assert_eq!(answers, expected);
    Ok(())
}

#[tokio::test]
async fn a_moved_submodule_pointer_is_a_change() -> Result<()> {
    let (fixture, sub) = Fixture::with_submodule()?;
    assert_eq!(fixture.changes("sub").await?, ["", "", "", ""]);

    commit(&sub, "two\n")?;
    let unstaged = fixture.changes("sub").await?;
    assert_eq!(unstaged, [" M sub|", "sub|", "sub|", "changed"]);

    git(&fixture.root, &["add", "sub"])?;
    let staged = fixture.changes("sub").await?;
    assert_eq!(staged, ["M  sub|", "sub|", "", "changed"]);
    Ok(())
}

#[tokio::test]
async fn a_staged_submodule_removal_is_a_change() -> Result<()> {
    let (fixture, sub) = Fixture::with_submodule()?;
    fs::remove_dir_all(&sub)?;
    let deleted = fixture.changes("sub").await?;
    assert_eq!(deleted, [" D sub|", "sub|", "sub|", "changed"]);

    git(&fixture.root, &["rm", "--quiet", "--cached", "sub"])?;
    let staged = fixture.changes("sub").await?;
    assert_eq!(staged, ["D  sub|", "sub|", "", "changed"]);
    Ok(())
}

#[tokio::test]
async fn a_linked_worktree_is_answered_from_its_own_index() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let linked = fixture.base.join("linked");
    let path = linked.to_string_lossy().into_owned();
    let add = ["worktree", "add", "--quiet", "-b", "topic", &path];
    git(&fixture.root, &add)?;
    fixture.configure_programs(&fixture.root)?;
    fs::write(linked.join(FILE), "two\n")?;
    assert_eq!(fixture.changes(FILE).await?, ["", "", "", ""]);

    fixture.root = linked;
    let runs = fixture.control(Status)?;
    assert!(runs.contains("filter"), "the fixture filter works: {runs}");
    let unstaged = fixture.changes(FILE).await?;
    assert_eq!(
        unstaged,
        [" M tracked.txt|", "tracked.txt|", "tracked.txt|", "changed"]
    );
    assert_eq!(fixture.take_runs()?, "");
    Ok(())
}

#[tokio::test]
async fn linked_worktree_status_honors_common_excludes() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let linked = fixture.base.join("linked");
    let path = linked.to_string_lossy();
    git(
        &fixture.root,
        &["worktree", "add", "--quiet", "--detach", &path],
    )?;
    fs::create_dir_all(fixture.root.join(".git/info"))?;
    fs::write(fixture.root.join(".git/info/exclude"), b"/target\n")?;
    symlink(&fixture.base, linked.join("target"))?;
    fs::write(linked.join("unowned.txt"), b"untracked\n")?;
    fixture.root = linked;

    let untracked = fixture.ask(Status, &["."]).await?;
    git(&fixture.root, &["add", "-f", "--", "target"])?;
    let staged = fixture.ask(Status, &["."]).await?;
    assert_eq!(
        [untracked, staged],
        ["?? unowned.txt|", "A  target|?? unowned.txt|"]
    );
    Ok(())
}

#[tokio::test]
async fn checkout_status_refuses_symlinked_exclude_metadata() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = fixture.base.join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("exclude"), b"/unowned.txt\n")?;
    fs::write(fixture.root.join("unowned.txt"), b"untracked\n")?;
    let info = fixture.root.join(".git/info");
    fs::remove_file(info.join("exclude"))?;
    symlink(outside.join("exclude"), info.join("exclude"))?;
    let linked_file = fixture.ask(Status, &["."]).await;

    fs::rename(&info, fixture.base.join("original-info"))?;
    symlink(outside, info)?;
    let linked_directory = fixture.ask(Status, &["."]).await;
    assert!(
        linked_file.is_err() && linked_directory.is_err(),
        "unsafe excludes yielded status: {linked_file:?}, {linked_directory:?}"
    );
    Ok(())
}

/// A partial clone fetches a missing object with a command its own configuration names.
#[tokio::test]
async fn a_missing_object_is_not_fetched() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.root;
    commit(root, "two\n")?;
    let transport = fixture.program("transport", "exit 1")?;
    for (name, value) in [
        ("core.repositoryFormatVersion", "1"),
        ("extensions.partialClone", "origin"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.url", "ssh://fixture.invalid/repository"),
        ("core.sshCommand", &transport),
    ] {
        git(root, &["config", name, value])?;
    }
    let tree = String::from_utf8(plain_git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?;
    let (directory, name) = tree.trim().split_at(2);
    fs::remove_file(root.join(".git/objects").join(directory).join(name))?;

    let staged = ["diff", "--cached", "--name-only", "-z"];
    let between = ["diff", "--name-only", "-z", "HEAD~1", "HEAD"];
    for args in [&staged[..], &between] {
        fixture.take_runs()?;
        let control = plain_git(root, args)?;
        assert!(!control.status.success(), "{args:?}: {control:?}");
        assert_ne!(fixture.take_runs()?, "", "{args:?}: the transport works");

        let answer = local_reads()?
            .git(&root.to_string_lossy(), args, BUDGET)
            .await?;
        assert_ne!(answer.status, GitExit::Code(0), "{args:?}");
        assert_eq!(fixture.take_runs()?, "", "{args:?}");
    }
    Ok(())
}

#[tokio::test]
async fn an_uninitialized_submodule_is_not_a_change() -> Result<()> {
    let (fixture, sub) = Fixture::with_submodule()?;
    fs::remove_dir_all(&sub)?;
    fs::create_dir(&sub)?;
    assert_eq!(fixture.changes("sub").await?, ["", "", "", ""]);
    Ok(())
}

/// The commit review and the base-merge proof permit something when nothing changed.
#[tokio::test]
async fn an_unreadable_submodule_head_never_reads_as_unchanged() -> Result<()> {
    let (fixture, sub) = Fixture::with_submodule()?;
    for question in [Unstaged, MergeChanges] {
        assert_eq!(fixture.ask(question, &[]).await?, "", "{question:?}");
    }
    fs::write(sub.join(".git/HEAD"), "unreadable\n")?;
    for question in [Unstaged, MergeChanges] {
        assert_ne!(fixture.ask(question, &[]).await?, "", "{question:?}");
    }
    Ok(())
}

#[tokio::test]
async fn changed_paths_tell_staged_unstaged_untracked_and_deleted_files_apart() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.root;
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join(".gitignore"), "ignored.txt\n")?;
    for name in [
        "deleted.txt",
        "edited.txt",
        "same.txt",
        "staged.txt",
        "dir/inner.txt",
    ] {
        fs::write(root.join(name), "one\n")?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "--quiet", "-m", "files"])?;
    for name in [
        "edited.txt",
        "staged.txt",
        "dir/inner.txt",
        "new.txt",
        "ignored.txt",
    ] {
        fs::write(root.join(name), "two\n")?;
    }
    git(root, &["add", "staged.txt"])?;
    fs::remove_file(root.join("deleted.txt"))?;

    let records = |answer: &str| -> BTreeSet<String> {
        answer.split_terminator('|').map(str::to_owned).collect()
    };
    let expect = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    };
    let asked = [
        "deleted.txt",
        "edited.txt",
        "ignored.txt",
        "new.txt",
        "same.txt",
        "staged.txt",
    ];
    assert_eq!(
        records(&fixture.ask(Status, &asked).await?),
        expect(&[
            " D deleted.txt",
            " M edited.txt",
            "?? new.txt",
            "M  staged.txt"
        ])
    );
    assert_eq!(fixture.ask(Status, &["*.txt"]).await?, "", "literal paths");
    assert_eq!(
        records(&fixture.ask(AgainstHead, &[]).await?),
        expect(&["deleted.txt", "dir/inner.txt", "edited.txt", "staged.txt"])
    );
    assert_eq!(
        records(&fixture.ask(Unstaged, &[]).await?),
        expect(&["deleted.txt", "dir/inner.txt", "edited.txt"])
    );

    let reads = local_reads()?;
    let nested = root.join("dir");
    let nested = nested.to_string_lossy();
    for (pathspecs, expected) in [
        (&["inner.txt"][..], "dir/inner.txt|"),
        (&["*.txt"], "dir/inner.txt|"),
        (&[":/edited.txt"], "edited.txt|"),
        (&[":/same.txt"], ""),
        (&[":/", ":(exclude,top)d*"], "edited.txt|"),
        (&[":(exclude,top)d*"], "edited.txt|"),
        (&[":!inner.txt"], "deleted.txt|edited.txt|"),
    ] {
        let answer = ask(&reads, &nested, Unstaged, pathspecs).await?;
        assert_eq!(answer, expected, "{pathspecs:?}");
    }
    Ok(())
}

/// Git itself can read a checkout that borrows objects from another repository.
#[tokio::test]
async fn a_checkout_the_private_copy_refuses_has_no_answer() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.configure_programs(&fixture.root)?;
    fs::write(fixture.root.join(FILE), "two\n")?;
    let questions = [
        Status,
        AgainstHead,
        Unstaged,
        MergeChanges,
        Conflicted,
        MergeConflicts,
    ];
    for question in questions {
        fixture.ask(question, &[FILE]).await?;
    }
    let lender = fixture.base.join("lender");
    new_repository(&lender)?;
    let objects = lender.join(".git/objects");
    fs::write(
        fixture.root.join(".git/objects/info/alternates"),
        format!("{}\n", objects.display()),
    )?;

    let mut answers = Vec::new();
    for question in questions {
        assert_ne!(fixture.control(question)?, "", "{question:?}");
        let answer = fixture.ask(question, &[FILE]).await;
        let answered = answer.is_ok_and(|answer| !answer.starts_with("Code("));
        answers.push((question, answered, fixture.take_runs()?));
    }
    let expected = questions.map(|question| (question, false, String::new()));
    assert_eq!(answers, expected);
    Ok(())
}

#[tokio::test]
async fn a_spent_deadline_answers_timed_out() -> Result<()> {
    let fixture = Fixture::new()?;
    let cwd = fixture.root.to_string_lossy();
    let reads = host(
        pool("postgresql://test@127.0.0.1:1/test")?,
        EpochScope::Local,
        Instant::now(),
    );
    for question in [Status, AgainstHead, Unstaged, Conflicted] {
        let answer = ask(&reads, &cwd, question, &[FILE]).await;
        let error = answer.expect_err("no time is left");
        assert_eq!(
            error.downcast_ref::<GitChildError>(),
            Some(&GitChildError::TimedOut),
            "{question:?}"
        );
    }
    Ok(())
}

type GitCalls = Arc<Mutex<Vec<(String, String)>>>;

/// A node whose only directory is `NODE_CHECKOUT`; it records each Git request.
struct RecordingNode(GitCalls);

impl NodeCheckoutBackend for RecordingNode {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        assert_eq!(machine, REMOTE);
        match request {
            NodeRequest::Files { paths, .. } => Ok(NodeReply::Files(CheckoutFacts {
                root: NODE_CHECKOUT.into(),
                project_id: PROJECT.to_string(),
                home: "/fixture".into(),
                temp_dir: "/tmp".into(),
                files: paths
                    .into_iter()
                    .map(|path| PathFact {
                        resolved: path.clone(),
                        path,
                        kind: PathKind::Dir,
                        checkout_root: Some(NODE_CHECKOUT.into()),
                        git_common_dir: Some(format!("{NODE_CHECKOUT}/.git")),
                        project_root: Some(NODE_CHECKOUT.into()),
                        project_id: Some(PROJECT.to_string()),
                        data: None,
                        truncated: false,
                    })
                    .collect(),
            })),
            NodeRequest::Git { cwd, args, .. } => {
                let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
                self.0.lock().unwrap().push((cwd, args.join(" ")));
                Ok(NodeReply::Git(NodeGitResult {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: b"node.txt\0".to_vec(),
                    stderr: String::new(),
                    truncated: false,
                }))
            }
        }
    }
}

/// A node delivery is answered by one Git call on the node. The other rows here are the hub's.
#[tokio::test]
async fn a_node_delivery_asks_git_on_the_node() -> Result<()> {
    let calls = GitCalls::default();
    let node = Arc::clone(&calls);
    let reads = HookFactReads::new(
        pool("postgresql://test@127.0.0.1:1/test")?,
        EpochScope::Remote(REMOTE),
        PROJECT,
        SESSION,
        Some(MACHINE),
        Instant::now() + BUDGET,
        move || RecordingNode(Arc::clone(&node)),
    );
    for (question, answer, args) in [
        (
            Status,
            "node.txt|",
            "-c core.fsmonitor=false --literal-pathspecs --no-optional-locks status --porcelain=v1 -z --untracked-files=all -- a.txt",
        ),
        (
            AgainstHead,
            "node.txt|",
            "--literal-pathspecs -c core.fsmonitor=false diff HEAD --name-only -z --diff-filter=ACDMRTUXB",
        ),
        (
            Unstaged,
            "node.txt|",
            "diff --name-only --no-renames --no-relative --ignore-submodules=none -z -- a.txt",
        ),
        (
            MergeChanges,
            "changed",
            "status --porcelain --untracked-files=no",
        ),
        (
            Conflicted,
            "node.txt|",
            "--literal-pathspecs -c core.fsmonitor=false diff --name-only -z --diff-filter=U",
        ),
        (
            MergeConflicts,
            "node.txt|",
            "diff -z --name-only --diff-filter=U",
        ),
    ] {
        let answered = ask(&reads, NODE_CHECKOUT, question, &["a.txt"]).await?;
        assert_eq!(answered, answer, "{question:?}");
        let calls = std::mem::take(&mut *calls.lock().unwrap());
        let expected = [(NODE_CHECKOUT.to_owned(), args.to_owned())];
        assert_eq!(calls, expected, "{question:?}");
    }
    Ok(())
}
