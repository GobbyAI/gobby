use gobby_core::git_child::{GitExit, run_git};

use super::*;

const CHECKOUT: &str = "/synthetic/admitted/checkout";
const STATUS_ARGS: &[&str] = &[
    "for-each-ref",
    "--format=%(HEAD)\t%(refname:short)\t%(upstream:short)\t%(upstream:track)",
    "refs/heads/",
];

macro_rules! recorded {
    ($file:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/catalog_src_",
            $file,
            ".json"
        ))
    };
}

fn response(recording: &str, checkout: Option<&Path>) -> (StatusCode, Value) {
    let case: Value = serde_json::from_str(recording).expect("SRC corpus case");
    let response = &case["response"];
    let status = response["status"].as_u64().expect("recorded status");
    let status = StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
        .expect("valid status");
    let mut body = response["body"].clone();
    if body["repo_path"] == "@mask@" {
        body["repo_path"] = json!(checkout.expect("fixture checkout").to_string_lossy());
    }
    (status, body)
}

fn output(status: i32, stdout: &str, stderr: &str) -> GitOutput {
    GitOutput {
        status: GitExit::Code(status),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn src_4452_status_recorded_branch_metadata_and_trusted_counts() {
    let checkout = Path::new(CHECKOUT);
    for (recording, worktrees, clones, stdout) in [
        (
            recorded!("http_status_upstream_ahead_behind"),
            0,
            0,
            " \tincoming\t\t\n*\ttrunk\torigin/trunk\t[ahead 1, behind 1]\n",
        ),
        (
            recorded!("http_status_trunk_no_upstream"),
            0,
            0,
            " \ta\t\t\n \tb\t\t\n \tc\t\t\n*\ttrunk\t\t\n",
        ),
        (
            recorded!("http_status_worktree_and_clone_counts"),
            2,
            1,
            " \ta\t\t\n \tb\t\t\n \tc\t\t\n*\ttrunk\t\t\n",
        ),
    ] {
        let actual = status_with_git(
            Some(checkout),
            worktrees,
            clones,
            move |root, args, timeout| {
                assert_eq!(root, Path::new(CHECKOUT));
                assert_eq!(
                    args,
                    STATUS_ARGS.iter().map(OsString::from).collect::<Vec<_>>()
                );
                assert_eq!(timeout, Duration::from_secs(10));
                Ok(output(0, stdout, ""))
            },
        )
        .await;
        assert_eq!(actual, response(recording, Some(checkout)));
    }
}

#[tokio::test]
async fn src_4452_status_unknown_or_checkout_free_does_not_run_git() {
    for recording in [
        recorded!("http_status_unknown_project"),
        recorded!("http_status_checkout_free_project"),
    ] {
        let actual = status_with_git(None, 0, 0, |_, _, _| {
            panic!("no admitted checkout must never call Git")
        })
        .await;
        assert_eq!(actual, response(recording, None));
    }
    let actual = status_with_git(None, 2, 1, |_, _, _| panic!("counts alone never call Git")).await;
    let (status, mut expected) = response(recorded!("http_status_checkout_free_project"), None);
    expected["worktree_count"] = json!(2);
    expected["clone_count"] = json!(1);
    assert_eq!(actual, (status, expected));
}

#[tokio::test]
async fn src_4452_status_non_repo_directory_keeps_counts_and_path() {
    let actual = status_with_git(Some(Path::new(CHECKOUT)), 2, 1, |_, _, _| {
        Ok(output(
            128,
            "ignored output",
            "fatal: not a git repository (or any parent directory): .git\n",
        ))
    })
    .await;
    let (status, mut expected) = response(recorded!("http_status_checkout_free_project"), None);
    expected["repo_path"] = json!(CHECKOUT);
    expected["worktree_count"] = json!(2);
    expected["clone_count"] = json!(1);
    assert_eq!(actual, (status, expected));
}

#[tokio::test]
async fn src_4452_status_git_failures_return_fixed_details() {
    for (result, status, detail) in [
        (
            Err(GitChildError::TimedOut),
            StatusCode::GATEWAY_TIMEOUT,
            "Git status timed out",
        ),
        (
            Err(GitChildError::SpawnFailed),
            StatusCode::SERVICE_UNAVAILABLE,
            "Git status unavailable",
        ),
        (
            Ok(output(
                128,
                "raw stdout",
                "fatal: unrelated synthetic diagnostic",
            )),
            StatusCode::SERVICE_UNAVAILABLE,
            "Git status unavailable",
        ),
    ] {
        let actual = status_with_git(Some(Path::new(CHECKOUT)), 2, 1, |_, _, _| result).await;
        assert_eq!(actual, (status, json!({"detail": detail})));
    }
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let result = run_git(
        root,
        &args.iter().map(OsString::from).collect::<Vec<_>>(),
        None,
        Duration::from_secs(10),
    )
    .expect("fixture Git invocation");
    assert_eq!(result.status, GitExit::Code(0), "fixture command {args:?}");
    result.stdout
}

#[tokio::test]
async fn src_4452_status_enclosing_git_repository_reads_without_writes() {
    let enclosing = tempfile::tempdir().expect("fixture root");
    let checkout = enclosing.path().join("admitted-subfolder");
    git(
        enclosing.path(),
        &["init", "--initial-branch=main", "--template="],
    );
    git(
        enclosing.path(),
        &[
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--no-gpg-sign",
            "--allow-empty",
            "-m",
            "Initial commit",
        ],
    );
    std::fs::create_dir(&checkout).expect("plain admitted directory");
    let before_refs = git(enclosing.path(), &["show-ref"]);
    let before_status = git(enclosing.path(), &["status", "--porcelain"]);
    let actual = get_local_status(Some(&checkout), 0, 0).await;
    assert_eq!(
        actual,
        response(
            recorded!("confined_status_enclosing_git_repo"),
            Some(&checkout)
        )
    );
    assert_eq!(git(enclosing.path(), &["show-ref"]), before_refs);
    assert_eq!(
        git(enclosing.path(), &["status", "--porcelain"]),
        before_status
    );
}
