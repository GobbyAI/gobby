#![cfg(unix)]

use std::{path::Path, process::Command};

use gobby_plans::completion::{has_landed_recorded_task_commit, has_landed_task_commit};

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

#[test]
fn recorded_commit_prefix_must_resolve_identically_in_both_checkouts() {
    let runtime = runtime();
    let prove_recorded = |shared: &Path, validated: &Path, ids: &[&str]| {
        runtime.block_on(has_landed_recorded_task_commit(shared, validated, ids))
    };
    // Empty root commits with the fixed fixture identity and dates below share four hex digits.
    for (object_format, first_subject, second_subject) in [
        ("--object-format=sha1", "Collision 373", "Collision 379"),
        ("--object-format=sha256", "Collision 14", "Collision 252"),
    ] {
        let temp = tempfile::tempdir().expect("temporary checkout parent");
        let root = temp
            .path()
            .canonicalize()
            .expect("canonical temporary path");
        let shared = root.join("shared");
        let validated = root.join("validated");
        let other = root.join("other");
        init(&shared, object_format);
        init(&other, object_format);
        let head = commit(&shared, first_subject);
        let other_head = commit(&other, second_subject);
        let prefix = &head[..4];
        assert_ne!(head, other_head);
        assert_eq!(
            prefix,
            &other_head[..4],
            "collision fixture in {object_format}"
        );
        git(
            &shared,
            &[
                "worktree",
                "add",
                "--detach",
                validated.to_str().expect("fixture path"),
                &head,
            ],
        );

        assert!(
            prove_recorded(&shared, &validated, &[prefix]),
            "unique recorded prefix in {object_format}"
        );
        assert!(!prove_recorded(&shared, &other, &[prefix]));
        assert!(!prove_recorded(
            &shared,
            &validated,
            &["HEAD", &format!("{head}^{{commit}}")]
        ));

        let tree = git(&shared, &["rev-parse", "HEAD^{tree}"]);
        let colliding = git(&shared, &["commit-tree", &tree, "-m", second_subject]);
        assert_eq!(colliding, other_head);
        assert!(!prove_recorded(&shared, &validated, &[prefix]));
        assert!(prove_recorded(&shared, &validated, &[&head]));
    }
}

fn prove(shared: &Path, validated: &Path, commits: &[&str]) -> bool {
    runtime().block_on(has_landed_task_commit(shared, validated, commits))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("checkout read runtime")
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
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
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
