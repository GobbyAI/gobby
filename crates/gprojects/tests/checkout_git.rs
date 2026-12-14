//! Checkout Git contracts at the Projects route-family boundary.

use std::fs;

use axum::http::{Method, StatusCode};
use gobby_core::admission::ObjectScope;
use gobby_core::route_family::RouteFamily;
use serde_json::json;

use super::attachment_upload::{PROJECT, confined_caller, json_response};
use super::checkout_reads::{Checkout, REMOTE_PROJECT, get, git, serve};

const STATUS: &str = "/api/files/git-status";
const DIFF: &str = "/api/files/git-diff";

fn commit_fixture(checkout: &Checkout, names: &[&str]) {
    git(&checkout.local, &["init", "-q", "--initial-branch=fixture"]);
    for name in names {
        fs::write(checkout.local.join(name), b"before\n").unwrap();
    }
    git(&checkout.local, &["add", "--all"]);
    git(
        &checkout.local,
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
        &checkout,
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
    commit_fixture(&checkout, &["--note.txt", "note [draft].txt", "note d.txt"]);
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
