//! Checkout Git contracts at the Projects route-family boundary.

use std::fs;
use std::path::Path;

use axum::http::{Method, StatusCode};
use gobby_core::admission::ObjectScope;
use gobby_core::route_family::RouteFamily;
use serde_json::{Value, json};

use super::attachment_upload::{PROJECT, confined_caller, json_response};
use super::checkout_reads::{Checkout, REMOTE_PROJECT, get, git, serve};

const STATUS: &str = "/api/files/git-status";
const DIFF: &str = "/api/files/git-diff";

fn commit_fixture(root: &Path, names: &[&str]) {
    git(root, &["init", "-q", "--initial-branch=fixture"]);
    for name in names {
        fs::write(root.join(name), b"before\n").unwrap();
    }
    git(root, &["add", "--all"]);
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    );
}

#[tokio::test]
async fn status_matches_python() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    commit_fixture(
        &checkout.local,
        &["modified.txt", "deleted.txt", "original name.txt"],
    );
    git(
        &checkout.local,
        &["config", "--local", "status.renames", "true"],
    );
    fs::write(checkout.local.join("modified.txt"), b"after\n").unwrap();
    fs::remove_file(checkout.local.join("deleted.txt")).unwrap();
    git(
        &checkout.local,
        &["mv", "--", "original name.txt", "new name.txt"],
    );
    fs::write(checkout.local.join("untracked\nfile.txt"), b"new\n").unwrap();

    assert_eq!(
        checkout
            .json(&format!("{STATUS}?project_id={PROJECT}"))
            .await,
        (
            StatusCode::OK,
            json!({"branch": "fixture", "files": {
                "modified.txt": "M", "deleted.txt": "D", "new name.txt": "R",
                "untracked\nfile.txt": "??"
            }})
        )
    );
}

#[tokio::test]
async fn diff_matches_python() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    commit_fixture(
        &checkout.local,
        &["--note.txt", "note [draft].txt", "note d.txt"],
    );
    fs::write(checkout.local.join("--note.txt"), b"option-like value\n").unwrap();
    fs::write(checkout.local.join("note [draft].txt"), b"literal value\n").unwrap();
    fs::write(checkout.local.join("note d.txt"), b"unmatched value\n").unwrap();

    for (name, encoded, expected_line) in [
        ("--note.txt", "--note.txt", "+option-like value"),
        (
            "note [draft].txt",
            "note%20%5Bdraft%5D.txt",
            "+literal value",
        ),
    ] {
        let (status, body) = checkout
            .json(&format!("{DIFF}?project_id={PROJECT}&path={encoded}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["path"], name);
        let diff = body["diff"].as_str().unwrap();
        assert!(diff.lines().any(|line| line == expected_line));
        assert!(!diff.contains("unmatched value"));
    }
}

#[tokio::test]
async fn checkout_held_paths_and_git_refuse_escape() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    assert_eq!(
        checkout
            .json(&format!("{DIFF}?project_id={PROJECT}&path=../outside.txt"))
            .await,
        (
            StatusCode::FORBIDDEN,
            json!({"detail": "Path traversal not allowed"})
        )
    );
}

#[tokio::test]
async fn safe_spawn_errors_preserve_git_contracts() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    for (route, suffix, message) in [
        (STATUS, "", "Git status is unavailable"),
        (DIFF, "&path=file.txt", "Git diff is unavailable"),
    ] {
        assert_eq!(
            checkout
                .json(&format!("{route}?project_id={PROJECT}{suffix}"))
                .await,
            (StatusCode::SERVICE_UNAVAILABLE, json!({"detail": message}))
        );
    }
}

#[tokio::test]
async fn confined_git_selector_mismatch_refuses() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let family: &dyn RouteFamily<()> = &checkout.family;
    let scope = family.browser_scope().unwrap();
    for (route, suffix) in [(STATUS, ""), (DIFF, "&path=file.txt")] {
        assert_eq!(
            scope.object_scope(&Method::GET, route),
            Some(ObjectScope::ProjectSelector)
        );
        let uri = format!("{route}?project_id={REMOTE_PROJECT}{suffix}");
        let response = serve(&checkout.family, get(&uri, confined_caller())).await;
        assert_eq!(
            json_response(response).await,
            (
                StatusCode::FORBIDDEN,
                json!({"error": "Browser project mismatch"})
            )
        );
    }
}

async fn git_reads(checkout: &Checkout) -> [(StatusCode, Value); 2] {
    let status = get(&format!("{STATUS}?project_id={PROJECT}"), confined_caller());
    let diff = get(
        &format!("{DIFF}?project_id={PROJECT}&path=tracked.txt"),
        confined_caller(),
    );
    [
        json_response(serve(&checkout.family, status).await).await,
        json_response(serve(&checkout.family, diff).await).await,
    ]
}

fn unavailable_git_reads() -> [(StatusCode, Value); 2] {
    ["Git status is unavailable", "Git diff is unavailable"]
        .map(|detail| (StatusCode::SERVICE_UNAVAILABLE, json!({"detail": detail})))
}

#[tokio::test]
async fn enclosing_repository_is_not_the_registered_checkout() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let enclosing = checkout.local.parent().unwrap();
    commit_fixture(enclosing, &["local/tracked.txt", "enclosing.txt"]);
    fs::write(checkout.local.join("tracked.txt"), "checkout edit\n").unwrap();
    fs::write(enclosing.join("enclosing.txt"), "enclosing edit\n").unwrap();

    assert_eq!(git_reads(&checkout).await, unavailable_git_reads());
}

#[tokio::test]
async fn redirected_worktree_is_not_the_registered_checkout() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    commit_fixture(&checkout.local, &["tracked.txt"]);
    let other_root = checkout.local.with_file_name("alternate-worktree");
    fs::create_dir(&other_root).unwrap();
    fs::write(other_root.join("tracked.txt"), "alternate edit\n").unwrap();
    git(
        &checkout.local,
        &[
            "config",
            "--local",
            "core.worktree",
            other_root.to_str().unwrap(),
        ],
    );

    assert_eq!(git_reads(&checkout).await, unavailable_git_reads());
}

#[tokio::test]
async fn registered_linked_worktree_serves_its_own_git_data() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let source = checkout.local.with_file_name("source-worktree");
    fs::create_dir(&source).unwrap();
    commit_fixture(&source, &["tracked.txt"]);
    fs::remove_dir(&checkout.local).unwrap();
    git(
        &source,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-fixture",
            checkout.local.to_str().unwrap(),
        ],
    );
    assert!(checkout.local.join(".git").is_file());
    fs::write(checkout.local.join("tracked.txt"), "linked edit\n").unwrap();

    let [branch, (status, body)] = git_reads(&checkout).await;
    assert_eq!(
        branch,
        (
            StatusCode::OK,
            json!({"branch": "linked-fixture", "files": {"tracked.txt": "M"}})
        )
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["path"], "tracked.txt");
    assert!(
        body["diff"]
            .as_str()
            .unwrap()
            .lines()
            .any(|line| line == "+linked edit")
    );
}
