#![cfg(unix)]

use std::{path::Path, process::Command};

use gobby_plans::completion::has_landed_task_commit;

#[test]
fn one_commit_must_reach_both_heads() {
    for object_format in ["--object-format=sha1", "--object-format=sha256"] {
        let temp = tempfile::tempdir().expect("temporary checkout parent");
        let root = temp
            .path()
            .canonicalize()
            .expect("canonical temporary path");
        let shared = root.join("shared");
        let validated = root.join("validated");
        init(&shared, object_format);
        let common_commit = commit(&shared, "Common base");
        git(
            &shared,
            &[
                "worktree",
                "add",
                "--detach",
                validated.to_str().expect("fixture path"),
                &common_commit,
            ],
        );
        let shared_only = commit(&shared, "Shared side");
        let validated_only = commit(&validated, "Validated side");

        assert!(
            prove(&shared, &validated, &[&common_commit]),
            "common commit in {object_format}"
        );
        let missing_commit = "1".repeat(common_commit.len());
        assert!(
            prove(&shared, &validated, &[&missing_commit, &common_commit]),
            "missing recorded commit before common commit in {object_format}"
        );
        assert!(!prove(
            &shared,
            &validated,
            &[&shared_only, &validated_only]
        ));
    }
}

#[test]
fn unavailable_checkout_or_invalid_commit_proves_nothing() {
    let temp = tempfile::tempdir().expect("temporary checkout parent");
    let root = temp
        .path()
        .canonicalize()
        .expect("canonical temporary path");
    let shared = root.join("shared");
    init(&shared, "--object-format=sha256");
    let head = commit(&shared, "Base");
    let missing = root.join("missing");
    let hex_ref = "1".repeat(40);
    git(&shared, &["branch", &hex_ref]);
    git(
        &shared,
        &["tag", "--no-sign", "-a", "label", "-m", "Annotation"],
    );
    let tag_oid = git(&shared, &["rev-parse", "refs/tags/label"]);

    assert!(!prove(&shared, &missing, &[&head]));
    assert!(!prove(&missing, &shared, &[&head]));
    assert!(!prove(&shared, &shared, &["HEAD", &head[..12]]));
    assert!(!prove(&shared, &shared, &[&hex_ref]));
    assert!(!prove(&shared, &shared, &[&tag_oid]));
    assert!(!prove(&shared, &shared, &[]));
}

fn prove(shared: &Path, validated: &Path, commits: &[&str]) -> bool {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("checkout read runtime")
        .block_on(has_landed_task_commit(shared, validated, commits))
}

fn init(path: &Path, object_format: &str) {
    std::fs::create_dir(path).expect("checkout directory");
    git(
        path,
        &[
            "init",
            "--quiet",
            "--template=",
            "--initial-branch=main",
            object_format,
        ],
    );
}

fn commit(path: &Path, subject: &str) -> String {
    git(path, &["commit", "--quiet", "--allow-empty", "-m", subject]);
    git(path, &["rev-parse", "HEAD"])
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("fixture Git path"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(path)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .expect("run Git in fixture checkout");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 fixture output")
        .trim()
        .to_owned()
}
