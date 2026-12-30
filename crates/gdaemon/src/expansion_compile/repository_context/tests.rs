use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, ensure};
use gobby_core::checkout_paths::Target;
use tempfile::TempDir;

use super::{ByteLimits, collect_files};

const ROOM: ByteLimits = ByteLimits {
    per_file: 1024,
    total: 8192,
};

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?;
    ensure!(output.status.success(), "fixture Git command failed");
    Ok(())
}

fn repo() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    git(dir.path(), &["init", "--quiet"])?;
    Ok(dir)
}

fn hold_fixture_root(root: &Path) -> Result<OwnedFd> {
    Target::hold_root(&root.canonicalize()?)
        .map_err(|error| anyhow::anyhow!("could not hold fixture checkout: {error:?}"))
}

fn place(root: &Path, path: &str, content: &[u8], tracked: bool) -> Result<()> {
    let file = root.join(path);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(file, content)?;
    if tracked {
        git(root, &["add", "--force", "--", path])?;
    }
    Ok(())
}

#[tokio::test]
async fn only_tracked_regular_files_reach_context() -> Result<()> {
    let checkout = repo()?;
    let root = checkout.path();
    place(root, "accepted.rs", b"included_source", true)?;
    place(root, "untracked.rs", b"untracked_source", false)?;
    place(root, ".gitignore", b"ignored.rs\n", true)?;
    place(root, "ignored.rs", b"ignored_source", false)?;
    place(root, "alias.rs", b"old alias source", true)?;
    place(root, "nested/child.rs", b"old nested source", true)?;
    place(root, "other/child.rs", b"alternate_source", true)?;
    place(root, ".gobby/private.rs", b"gobby_source", true)?;
    fs::remove_file(root.join("alias.rs"))?;
    symlink("other/child.rs", root.join("alias.rs"))?;
    fs::rename(root.join("nested"), root.join("moved"))?;
    symlink("other", root.join("nested"))?;
    let omitted = [
        "untracked.rs",
        "ignored.rs",
        "alias.rs",
        "nested/child.rs",
        "../outside.rs",
        ".git/config",
    ];
    let paths = ["accepted.rs", ".gobby/private.rs"]
        .into_iter()
        .chain(omitted)
        .collect::<Vec<_>>();
    let report = collect_files(&hold_fixture_root(root)?, &paths, ROOM).await?;
    assert!(report.prompt.contains("accepted.rs"));
    assert!(report.prompt.contains("included_source"));
    assert!(report.prompt.contains(".gobby/private.rs\ngobby_source"));
    assert!(report.prompt.contains("2 not tracked"));
    assert!(report.prompt.contains("2 unreadable"));
    assert!(report.prompt.contains("2 excluded path"));
    for path in omitted {
        assert!(!report.prompt.contains(path));
    }
    for content in ["untracked_source", "ignored_source", "alternate_source"] {
        assert!(!report.prompt.contains(content));
    }
    Ok(())
}

#[tokio::test]
async fn gobby_files_still_require_tracking_and_a_non_sensitive_name() -> Result<()> {
    let checkout = repo()?;
    let root = checkout.path();
    let plan = ".gobby/plans/implementation.md";
    let untracked = ".gobby/plans/local-notes.md";
    let sensitive = ".gobby/plans/SECRET.toml";
    let git_metadata = ".GiT/config";
    place(root, plan, b"tracked_plan_fixture", true)?;
    place(root, untracked, b"untracked_plan_fixture", false)?;
    place(root, sensitive, b"sensitive_plan_fixture", true)?;
    let report = collect_files(
        &hold_fixture_root(root)?,
        &[plan, untracked, sensitive, git_metadata],
        ROOM,
    )
    .await?;
    assert!(
        report
            .prompt
            .contains(".gobby/plans/implementation.md\ntracked_plan_fixture")
    );
    assert!(report.prompt.contains("1 not tracked"));
    assert!(report.prompt.contains("1 sensitive name"));
    assert!(report.prompt.contains("1 excluded path"));
    for omitted in [
        untracked,
        sensitive,
        git_metadata,
        "untracked_plan_fixture",
        "sensitive_plan_fixture",
    ] {
        assert!(!report.prompt.contains(omitted));
    }
    Ok(())
}

#[tokio::test]
async fn sensitive_path_groups_are_counted_without_names_or_bytes() -> Result<()> {
    let checkout = repo()?;
    let root = checkout.path();
    let paths = [
        ".ENV",
        ".env.ProD",
        "x.Pem",
        "x.KEY",
        "x.p12",
        "x.PfX",
        "ID_fixture",
        ".NetRc",
        ".NPMRC",
        ".PYPIrc",
        "credential.JSON",
        "my-secret.YAML",
        "CREDENTIAL.yml",
        "secret.toml",
        "some-credential.INI",
        "a_secret.TXT",
    ];
    place(root, "script.rs", b"visible_source", true)?;
    for path in paths {
        place(root, path, b"omitted_fixture_bytes", true)?;
    }
    let candidates = ["script.rs"].into_iter().chain(paths).collect::<Vec<_>>();
    let report = collect_files(&hold_fixture_root(root)?, &candidates, ROOM).await?;
    assert!(report.prompt.contains("visible_source"));
    assert!(report.prompt.contains("16 sensitive name"));
    assert!(!report.prompt.contains("omitted_fixture_bytes"));
    for path in paths {
        assert!(!report.prompt.contains(path));
    }
    Ok(())
}

#[tokio::test]
async fn caps_omit_whole_files_and_encoding_failures() -> Result<()> {
    let checkout = repo()?;
    let root = checkout.path();
    place(root, "first.rs", b"1234567890", true)?;
    place(root, "oversize.rs", b"6violations", true)?;
    place(root, "invalid.rs", b"\xff\xfe", true)?;
    place(root, "overflow.rs", b"last", true)?;
    place(root, "fits.rs", b"ok", true)?;
    let report = collect_files(
        &hold_fixture_root(root)?,
        &[
            "first.rs",
            "oversize.rs",
            "invalid.rs",
            "overflow.rs",
            "fits.rs",
        ],
        ByteLimits {
            per_file: 10,
            total: 12,
        },
    )
    .await?;
    assert!(report.prompt.contains("1234567890"));
    assert!(report.prompt.contains("fits.rs\nok"));
    assert!(report.prompt.contains("1 file too large"));
    assert!(report.prompt.contains("1 total byte limit"));
    assert!(report.prompt.contains("1 invalid UTF-8"));
    for text in [
        "oversize.rs",
        "invalid.rs",
        "overflow.rs",
        "6violations",
        "last",
    ] {
        assert!(!report.prompt.contains(text));
    }
    Ok(())
}

#[tokio::test]
async fn repeated_mentions_do_not_take_a_file_slot() -> Result<()> {
    let checkout = repo()?;
    let root = checkout.path();
    let paths = (0..9)
        .map(|index| format!("file-{index}.rs"))
        .collect::<Vec<_>>();
    for path in &paths {
        place(root, path, path.as_bytes(), true)?;
    }
    let candidates = [paths[0].as_str()]
        .into_iter()
        .chain(paths.iter().map(String::as_str))
        .collect::<Vec<_>>();
    let report = collect_files(&hold_fixture_root(root)?, &candidates, ROOM).await?;
    assert_eq!(report.prompt.matches("### ").count(), 8);
    assert!(report.prompt.contains("file-7.rs"));
    assert!(!report.prompt.contains("file-8.rs"));
    assert!(report.prompt.contains("1 file count limit"));
    Ok(())
}
