//! What the guard admits from a repository's own Git configuration, attributes and tracked
//! links, and what every child process runs with whatever that configuration says.

use std::os::unix::fs::{PermissionsExt, symlink};

use super::operations::{fresh_from, oid, start_main};
use super::repository::Repository;
use super::*;

const CONFIG: &str = ".git/config";

/// A repository with one commit.
fn plain() -> Result<TempDir> {
    let repo = repository()?;
    let root = repo.path();
    fs::write(root.join("file.txt"), "text\n")?;
    git(root, &["add", "file.txt"], 0)?;
    git(root, &["commit", "-m", "base"], 0)?;
    Ok(repo)
}

/// Why the checkout is refused, or nothing when Git ran in it.
fn status(root: &Path) -> Option<GitVerificationError> {
    verify_git(root, &[OsString::from("status")], TIMEOUT).err()
}

/// Appends each snippet to the file in turn and returns the refusal each one gets.
fn refusals<'a>(
    root: &Path,
    file: &str,
    snippets: &[&'a str],
) -> Result<Vec<(&'a str, Option<GitVerificationError>)>> {
    let path = root.join(file);
    let original = fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(status(root), None, "admitted without a snippet");
    let mut seen = Vec::new();
    for snippet in snippets {
        fs::write(&path, format!("{original}\n{snippet}\n"))?;
        seen.push((*snippet, status(root)));
    }
    fs::write(&path, original)?;
    Ok(seen)
}

fn admitted<'a>(snippets: &[&'a str]) -> Vec<(&'a str, Option<GitVerificationError>)> {
    snippets.iter().map(|snippet| (*snippet, None)).collect()
}

fn refused_attributes<'a>(snippets: &[&'a str]) -> Vec<(&'a str, Option<GitVerificationError>)> {
    snippets
        .iter()
        .map(|snippet| {
            (
                *snippet,
                Some(GitVerificationError::RefusedSetting("attributes".into())),
            )
        })
        .collect()
}

#[test]
fn settings_that_cannot_reach_a_child_are_admitted() -> Result<()> {
    let repo = plain()?;
    let snippets = [
        "[core]\n\thooksPath = .githooks",
        "[core]\n\thooksPath = /opt/fixture/hooks",
        "[branch \"main\"]\n\tvscode-merge-base = origin/main",
        "[branch \"release.1.0\"]\n\tvscode-merge-base = origin/main",
        "[coderabbit]\n\tbaseBranch = main",
        "[coderabbit]\n\tdefaultBranch = main",
    ];
    assert_eq!(
        refusals(repo.path(), CONFIG, &snippets)?,
        admitted(&snippets)
    );
    Ok(())
}

#[test]
fn every_other_setting_is_refused() -> Result<()> {
    let repo = plain()?;
    // Each snippet with the name its refusal gives.
    let cases = [
        // Near misses of the admitted names.
        (
            "[branch \"main\"]\n\tvscode-merge-base-extra = origin/main",
            "branch.vscode-merge-base-extra",
        ),
        (
            "[branch \"main\"]\n\tdescription = text",
            "branch.description",
        ),
        (
            "[vscode-merge-base]\n\tmain = origin/main",
            "vscode-merge-base.main",
        ),
        ("[coderabbit]\n\tother = main", "coderabbit.other"),
        (
            "[coderabbit \"nested\"]\n\tbaseBranch = main",
            "coderabbit.basebranch",
        ),
        // Malformed values of admitted names.
        ("[core]\n\thooksPath", "core.hookspath"),
        ("[core]\n\thooksPath = \"one\\ntwo\"", "core.hookspath"),
        (
            "[branch \"main\"]\n\tvscode-merge-base = \"one\\ntwo\"",
            "branch.vscode-merge-base",
        ),
        (
            "[coderabbit]\n\tbaseBranch = \"one\\ntwo\"",
            "coderabbit.basebranch",
        ),
        // Old Git reads a boolean here as the path of a hook.
        ("[core]\n\tfsmonitor = true", "core.fsmonitor"),
        ("[core]\n\tfsmonitor = .githooks/monitor", "core.fsmonitor"),
        ("[core]\n\tsparseCheckout = true", "core.sparsecheckout"),
        // Settings that name a program.
        ("[diff]\n\texternal = fixture", "diff.external"),
        ("[diff \"python\"]\n\tcommand = fixture", "diff.command"),
        ("[diff \"python\"]\n\ttextconv = fixture", "diff.textconv"),
        ("[merge \"fixture\"]\n\tdriver = fixture", "merge.driver"),
        ("[filter \"fixture\"]\n\tclean = fixture", "filter.clean"),
        (
            "[filter \"fixture\"]\n\tprocess = fixture",
            "filter.process",
        ),
        ("[gpg]\n\tprogram = fixture", "gpg.program"),
        ("[include]\n\tpath = fixture", "include.path"),
        (
            "[extensions]\n\tworktreeConfig = true",
            "extensions.worktreeconfig",
        ),
    ];
    let expected = cases.map(|(snippet, name)| {
        let refusal = GitVerificationError::RefusedSetting(name.to_owned());
        (snippet, Some(refusal))
    });
    assert_eq!(
        refusals(repo.path(), CONFIG, &cases.map(|(snippet, _)| snippet))?,
        expected
    );
    Ok(())
}

#[test]
fn attributes_that_run_nothing_are_admitted() -> Result<()> {
    let repo = plain()?;
    let snippets = [
        "*.txt diff=python",
        "*.txt diff",
        "*.txt -diff",
        "*.txt merge",
        "*.txt -merge",
        "*.txt merge=text",
        "*.txt merge=binary",
        "*.txt binary",
        "*.txt text eol=lf",
    ];
    for file in [".gitattributes", ".git/info/attributes"] {
        fs::create_dir_all(repo.path().join(".git/info"))?;
        fs::write(repo.path().join(file), "")?;
        git(repo.path(), &["add", "."], 0)?;
        assert_eq!(
            refusals(repo.path(), file, &snippets)?,
            admitted(&snippets),
            "{file}"
        );
    }
    Ok(())
}

#[test]
fn generic_checkout_verification_keeps_its_strict_attribute_guard() -> Result<()> {
    let repo = plain()?;
    let snippets = [
        "*.txt merge=union",
        "*.txt merge=fixture",
        "*.txt filter=fixture",
        "*.txt working-tree-encoding=UTF-16",
        "[attr]fixture filter=fixture\n*.txt fixture",
        "[attr]fixture merge=union\n*.txt fixture",
    ];
    fs::write(repo.path().join(".gitattributes"), "")?;
    git(repo.path(), &["add", "."], 0)?;
    assert_eq!(
        refusals(repo.path(), ".gitattributes", &snippets)?,
        refused_attributes(&snippets)
    );
    // The two last snippets define a macro, which Git ignores outside the top-level file and
    // the repository's own one.
    fs::create_dir_all(repo.path().join(".git/info"))?;
    assert_eq!(
        refusals(repo.path(), ".git/info/attributes", &snippets)?,
        refused_attributes(&snippets)
    );
    Ok(())
}

#[tokio::test]
async fn held_merge_reads_its_target_and_incoming_attribute_views() -> Result<()> {
    let repo = plain()?;
    let root = repo.path().canonicalize()?;
    let head_path = root.join(".git/refs/heads/main");
    let initial = fs::read_to_string(&head_path)?;
    git(&root, &["switch", "-c", "incoming"], 0)?;
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/attributes"), "file.txt merge=union\n")?;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/file.txt"), "next\n")?;
    fs::write(root.join("nested/.gitattributes"), "file.txt merge=union\n")?;
    git(&root, &["add", "nested"], 0)?;
    git(&root, &["commit", "-m", "Nested attribute"], 0)?;
    git(&root, &["switch", "main"], 0)?;
    let held = Repository::open_landing(&root, TIMEOUT)
        .await
        .expect("held landing checkout");
    let incoming = held
        .oid("refs/heads/incoming")
        .await
        .expect("incoming commit");
    held.landing_preflight(&incoming)
        .await
        .expect("built-in union on both attribute views");
    drop(held);

    use crate::checkout_guard::{Change, ChangeError, CheckoutAuthority, GuardedCheckout};

    struct ChangeAttributes(std::path::PathBuf);

    impl CheckoutAuthority for ChangeAttributes {
        type Error = std::io::Error;

        async fn check(&self) -> Result<(), Self::Error> {
            fs::write(&self.0, "file.txt working-tree-encoding=UTF-32\n")
        }
    }

    let checkout = GuardedCheckout::open_landing(&root, TIMEOUT)
        .await
        .expect("guarded landing checkout");
    let authority = ChangeAttributes(root.join(".git/info/attributes"));
    let refused = checkout.change(&authority, Change::Merge(&incoming)).await;
    assert!(matches!(
        refused,
        Err(ChangeError::Refused(GitVerificationError::RefusedSetting(setting)))
            if setting == "working-tree-encoding at file.txt"
    ));
    assert!(!root.join("nested").exists());
    assert_eq!(fs::read_to_string(head_path)?, initial);
    Ok(())
}

/// 1,100 names of about 2,800 bytes: more than one process takes as arguments, by count and by
/// size. Git tracks them without a file on disk.
#[tokio::test]
async fn long_names_are_checked_in_batches_that_fit_one_process() -> Result<()> {
    let repo = plain()?;
    let root = repo.path().canonicalize()?;
    let blob = oid(&root, "HEAD:file.txt")?;
    let folder = vec!["d".repeat(200); 14].join("/");
    let entries: String = (0..1100)
        .map(|n| format!("100644 {blob}\t{folder}/{n:04}\n"))
        .collect();
    let args = ["update-index", "--index-info"].map(OsString::from);
    let indexed = run_git(&root, &args, Some(entries.as_bytes()), TIMEOUT)?;
    assert_eq!(indexed.status, GitExit::Code(0));

    let held = Repository::acquire(&root, TIMEOUT).await.expect("held");
    assert_eq!(held.check_attrs(None).await, Ok(()));
    // The last name is checked too.
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/attributes"), "1099 filter=fixture\n")?;
    assert_eq!(
        held.check_attrs(None).await,
        Err(GitVerificationError::RefusedSetting("attributes".into()))
    );
    Ok(())
}

/// Only Git's own blanks separate attributes and indent a comment.
#[test]
fn an_unusual_blank_or_file_name_hides_no_attribute() -> Result<()> {
    let repo = plain()?;
    let snippets = [
        "\u{a0}# filter=fixture",
        "*.txt merge=text\u{c}fixture",
        "*.txt merge=text\u{a0}fixture",
    ];
    fs::write(repo.path().join(".gitattributes"), "")?;
    git(repo.path(), &["add", "."], 0)?;
    assert_eq!(
        refusals(repo.path(), ".gitattributes", &snippets)?,
        refused_attributes(&snippets)
    );
    // A file system that ignores case gives Git this file for `.gitattributes`.
    fs::create_dir(repo.path().join("nested"))?;
    fs::write(
        repo.path().join("nested/.GitAttributes"),
        "*.none filter=fixture\n",
    )?;
    git(repo.path(), &["add", "."], 0)?;
    assert_eq!(
        status(repo.path()),
        Some(GitVerificationError::RefusedSetting("attributes".into()))
    );
    Ok(())
}

#[tokio::test]
async fn a_diff_with_a_named_attribute_runs_no_program() -> Result<()> {
    let repo = plain()?;
    let root = repo.path().canonicalize()?;
    fs::write(root.join(".gitattributes"), "*.txt diff=fixture\n")?;
    git(&root, &["add", "."], 0)?;
    git(&root, &["commit", "-m", "attributes"], 0)?;
    fs::write(root.join("file.txt"), "changed\n")?;
    let program = root.join(".git/fixture-driver");
    let marker = root.join(".git/fixture-driver-ran");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\n: > '{}'\n",
            marker.to_str().expect("UTF-8 root")
        ),
    )?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;

    let open = Repository::open(&root, TIMEOUT).await.expect("admitted");
    let diff = open.text(&["diff", "HEAD"]).await.expect("diff");
    assert!(diff.contains("-text\n+changed"), "{diff}");

    let program = program.to_str().expect("UTF-8 root");
    git(&root, &["config", "diff.fixture.command", program], 0)?;
    git(&root, &["diff", "HEAD"], 0)?;
    assert!(marker.exists(), "the driver runs under an ordinary Git");
    fs::remove_file(&marker)?;
    assert_eq!(
        Repository::open(&root, TIMEOUT).await.err(),
        Some(GitVerificationError::RefusedSetting(
            "diff.command".to_owned()
        ))
    );
    assert!(!marker.exists());
    Ok(())
}

/// The launcher's side of the guard: whatever the repository sets, a child sees the fixed
/// value. The guard is not consulted here, so a key it admits is still harmless.
#[tokio::test]
async fn every_child_overrides_the_repository_settings() -> Result<()> {
    let repo = plain()?;
    let root = repo.path().canonicalize()?;
    let hooks = root.join(".git/fixture-hooks");
    let marker = root.join(".git/fixture-hook-ran");
    fs::create_dir(&hooks)?;
    let hook = hooks.join("post-commit");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\n: > '{}'\n",
            marker.to_str().expect("UTF-8 root")
        ),
    )?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    let hooks = hooks.to_str().expect("UTF-8 root");
    let fixed = [
        ("core.hooksPath", hooks, "/dev/null"),
        ("core.fsmonitor", "true", "false"),
        ("core.attributesFile", "/fixture", "/dev/null"),
        ("core.useReplaceRefs", "true", "false"),
        ("core.untrackedCache", "true", "false"),
        ("core.splitIndex", "true", "false"),
        ("core.sparseCheckout", "true", "false"),
        ("core.protectHFS", "false", "true"),
        ("core.protectNTFS", "false", "true"),
        ("commit.gpgSign", "true", "false"),
        ("merge.autoStash", "true", "false"),
        ("rerere.enabled", "true", "false"),
        ("submodule.recurse", "true", "false"),
        ("gc.auto", "1", "0"),
        ("maintenance.auto", "true", "false"),
        ("protocol.allow", "always", "never"),
    ];
    git(&root, &["config", "core.hooksPath", hooks], 0)?;
    git(&root, &["commit", "--allow-empty", "-m", "control"], 0)?;
    assert!(marker.exists(), "the hook runs under an ordinary Git");
    fs::remove_file(&marker)?;
    for (key, hostile, _) in fixed {
        git(&root, &["config", key, hostile], 0)?;
    }

    let repo = Repository::acquire(&root, TIMEOUT)
        .await
        .expect("held checkout");
    for (key, _, expected) in fixed {
        let seen = repo.text(&["config", "--get", key]).await;
        assert_eq!(seen.as_deref(), Ok(expected), "{key}");
    }
    let commit = repo
        .run(&["commit", "--allow-empty", "-m", "fixture"])
        .await
        .expect("commit");
    assert_eq!(commit.status, GitExit::Code(0));
    assert!(!marker.exists(), "no hook runs under the launcher");
    Ok(())
}

#[test]
fn a_tracked_link_is_admitted_and_a_gitlink_is_not() -> Result<()> {
    let repo = plain()?;
    let root = repo.path();
    symlink("file.txt", root.join("tracked-link"))?;
    git(root, &["add", "tracked-link"], 0)?;
    git(root, &["commit", "-m", "link"], 0)?;
    assert_eq!(status(root), None);
    let entry = format!("160000,{},nested", oid(root, "HEAD")?);
    git(root, &["update-index", "--add", "--cacheinfo", &entry], 0)?;
    assert_eq!(status(root), Some(GitVerificationError::RefusedCheckout));

    let attributes = plain()?;
    let root = attributes.path();
    symlink("file.txt", root.join(".gitattributes"))?;
    git(root, &["add", ".gitattributes"], 0)?;
    assert_eq!(status(root), Some(GitVerificationError::RefusedCheckout));
    Ok(())
}

type Change = fn(&Path) -> Result<()>;

/// `main` and `topic` start from one commit with a tracked link, then each side makes its change.
fn linked(ours: Change, theirs: Change) -> Result<TempDir> {
    let repo = plain()?;
    let root = repo.path();
    fs::create_dir(root.join("nested"))?;
    symlink("file.txt", root.join("tracked-link"))?;
    symlink("../file.txt", root.join("nested/inner-link"))?;
    let commit = |message: &str| -> Result<()> {
        git(root, &["add", "--all"], 0)?;
        git(root, &["commit", "--allow-empty", "-m", message], 0)
    };
    commit("links")?;
    git(root, &["switch", "-c", "topic"], 0)?;
    theirs(root)?;
    commit("topic")?;
    git(root, &["switch", "main"], 0)?;
    ours(root)?;
    commit("main")?;
    Ok(repo)
}

fn no_change(_: &Path) -> Result<()> {
    Ok(())
}

fn add_file(root: &Path) -> Result<()> {
    Ok(fs::write(root.join("incoming.txt"), "incoming\n")?)
}

fn add_link(root: &Path) -> Result<()> {
    Ok(symlink("file.txt", root.join("added-link"))?)
}

fn remove_link(root: &Path) -> Result<()> {
    Ok(fs::remove_file(root.join("tracked-link"))?)
}

fn retarget_link(root: &Path) -> Result<()> {
    remove_link(root)?;
    Ok(symlink("nested", root.join("tracked-link"))?)
}

fn replace_link_with_file(root: &Path) -> Result<()> {
    remove_link(root)?;
    Ok(fs::write(root.join("tracked-link"), "file.txt")?)
}

fn replace_link_with_directory(root: &Path) -> Result<()> {
    remove_link(root)?;
    fs::create_dir(root.join("tracked-link"))?;
    Ok(fs::write(root.join("tracked-link/file.txt"), "text\n")?)
}

fn replace_the_directory_above_a_link(root: &Path) -> Result<()> {
    fs::remove_dir_all(root.join("nested"))?;
    Ok(fs::write(root.join("nested"), "text\n")?)
}

#[tokio::test]
async fn a_merge_that_leaves_links_alone_starts() -> Result<()> {
    let fixture = fresh_from(|| linked(no_change, add_file)).await?;
    let root = fixture.repo.path();
    let started = start_main(&fixture).await;
    assert_eq!(started["success"], true, "{started}");
    assert_eq!(oid(root, "MERGE_HEAD")?, oid(root, "topic")?);
    assert_eq!(
        fs::read_link(root.join("tracked-link"))?,
        Path::new("file.txt")
    );
    Ok(())
}

async fn assert_link_change_refused(ours: Change, theirs: Change, path: &str) -> Result<()> {
    let fixture = fresh_from(move || linked(ours, theirs)).await?;
    let root = fixture.repo.path();
    let head = oid(root, "HEAD")?;
    let index = fs::read(root.join(".git/index"))?;
    let refused = start_main(&fixture).await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(!root.join(".git/MERGE_HEAD").exists(), "{refused}");
    assert_eq!(oid(root, "HEAD")?, head);
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|text| text.contains(path)),
        "the refusal names {path}: {refused}"
    );
    Ok(())
}

#[tokio::test]
async fn a_merge_that_adds_a_link_is_refused() -> Result<()> {
    assert_link_change_refused(no_change, add_link, "added-link").await
}

#[tokio::test]
async fn a_merge_that_removes_a_link_is_refused() -> Result<()> {
    assert_link_change_refused(no_change, remove_link, "tracked-link").await
}

#[tokio::test]
async fn a_merge_that_retargets_a_link_is_refused() -> Result<()> {
    assert_link_change_refused(no_change, retarget_link, "tracked-link").await
}

#[tokio::test]
async fn a_merge_that_turns_a_link_into_a_file_is_refused() -> Result<()> {
    assert_link_change_refused(no_change, replace_link_with_file, "tracked-link").await
}

#[tokio::test]
async fn a_merge_that_turns_a_link_into_a_directory_is_refused() -> Result<()> {
    assert_link_change_refused(no_change, replace_link_with_directory, "tracked-link").await
}

#[tokio::test]
async fn a_merge_that_replaces_the_directory_above_a_link_is_refused() -> Result<()> {
    let above = replace_the_directory_above_a_link;
    assert_link_change_refused(no_change, above, "nested/inner-link").await
}

/// A prediction refuses the links a merge refuses, whichever side is checked out.
#[tokio::test]
async fn a_prediction_compares_the_links_of_both_branches() -> Result<()> {
    let predict = async |ours: Change, theirs: Change| -> Result<_> {
        let repo = linked(ours, theirs)?;
        let root = repo.path().canonicalize()?;
        let (main, topic) = (oid(&root, "main")?, oid(&root, "topic")?);
        let held = Repository::acquire(&root, TIMEOUT).await.expect("held");
        let mut seen = Vec::new();
        for (a, b) in [(&main, &topic), (&topic, &main)] {
            seen.push(held.merge_tree(a, b).await.map(|output| output.status));
        }
        Ok(seen)
    };
    let clean = || Ok(GitExit::Code(0));
    let refused = |path: &str| Err(GitVerificationError::RefusedLink(path.to_owned()));
    assert_eq!(predict(no_change, add_file).await?, [clean(), clean()]);
    assert_eq!(
        predict(no_change, add_link).await?,
        [refused("added-link"), refused("added-link")]
    );
    // Only the merge base lacks this link.
    assert_eq!(
        predict(add_link, add_link).await?,
        [refused("added-link"), refused("added-link")]
    );
    Ok(())
}

/// Both tips agree on the link here; only the merge base does not have it.
#[tokio::test]
async fn a_link_added_alike_on_both_sides_is_refused() -> Result<()> {
    assert_link_change_refused(add_link, add_link, "added-link").await
}

#[tokio::test]
async fn a_link_changed_on_our_side_only_is_refused() -> Result<()> {
    assert_link_change_refused(retarget_link, add_file, "tracked-link").await
}

#[tokio::test]
async fn a_refused_setting_is_named_without_its_middle_part_or_value() -> Result<()> {
    let fixture = fresh_from(divergent_checkout).await?;
    let root = fixture.repo.path();
    git(
        root,
        &["config", "filter.private-name.clean", "private-value"],
        0,
    )?;
    let refused = start_main(&fixture).await;
    assert_eq!(refused["error_code"], "git_execution_unavailable");
    let text = refused.to_string();
    assert!(!text.contains("private-name"), "{refused}");
    assert!(!text.contains("private-value"), "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|text| text.contains("filter") && text.contains("clean")),
        "{refused}"
    );
    Ok(())
}
