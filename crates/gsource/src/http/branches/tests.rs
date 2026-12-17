use gobby_core::git_child::run_git;

use super::*;

const CHECKOUT: &str = "/synthetic/admitted/checkout";
const CURRENT: &[&str] = &["branch", "--show-current"];
const LOCAL: &[&str] = &[
    "for-each-ref",
    "--format=%(refname:short)\t%(upstream:short)\t%(upstream:track)\t%(committerdate:iso8601)",
    "refs/heads/",
];
const REMOTE: &[&str] = &[
    "for-each-ref",
    "--format=%(refname:short)\t%(committerdate:iso8601)",
    "refs/remotes/origin/",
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

fn response(recording: &str) -> (StatusCode, Value) {
    let case: Value = serde_json::from_str(recording).expect("SRC corpus case");
    let response = &case["response"];
    let status = response["status"].as_u64().expect("recorded status");
    let status = StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
        .expect("valid HTTP status");
    (status, response["body"].clone())
}

fn output(status: i32, stdout: &str) -> GitOutput {
    GitOutput {
        status: GitExit::Code(status),
        stdout: stdout.as_bytes().to_vec(),
        stderr: b"synthetic diagnostic".to_vec(),
    }
}

#[tokio::test]
async fn src_4387_branches_recorded_rows_preserve_order_and_trusted_ids() {
    let expected = response(recorded!("http_branches_local_upstream_worktree"));
    let id = expected.1["branches"][0]["worktree_id"]
        .as_str()
        .expect("recorded worktree ID")
        .parse::<Uuid>()
        .expect("valid worktree UUID");
    let worktrees = HashMap::from([("incoming".to_owned(), id), ("published".to_owned(), id)]);
    let mut commands = [CURRENT, LOCAL, REMOTE].into_iter().zip([
        "trunk\n",
        "incoming\t\t\t2026-01-01 00:00:02 +0000\ntrunk\torigin/trunk\t[ahead 1, behind 1]\t2026-01-01 00:00:03 +0000\n",
        "origin/HEAD\t2026-01-01 00:00:02 +0000\norigin\t2026-01-01 00:00:02 +0000\norigin/published\t2026-01-01 00:00:02 +0000\norigin/trunk\t2026-01-01 00:00:02 +0000\n",
    ]);
    let actual = list_with_git(
        Some(Path::new(CHECKOUT)),
        &worktrees,
        move |root, args, timeout| {
            let (expected, stdout) = commands.next().expect("only the three Git reads");
            assert_eq!(root, Path::new(CHECKOUT));
            assert_eq!(
                args,
                expected.iter().map(OsString::from).collect::<Vec<_>>()
            );
            assert_eq!(
                timeout,
                Duration::from_secs(if expected == CURRENT { 10 } else { 15 })
            );
            Ok(output(0, stdout))
        },
    )
    .await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn src_4387_branches_missing_checkout_matches_unknown_project() {
    let actual = list_with_git(None, &HashMap::new(), |_, _, _| {
        panic!("no admitted checkout must never call Git")
    })
    .await;
    assert_eq!(actual, response(recorded!("http_branches_unknown_project")));
}

#[tokio::test]
async fn src_4387_branches_child_errors_preserve_only_completed_rows() {
    let mut commands = [
        Ok(output(1, "failed output is ignored")),
        Ok(output(
            0,
            "incoming\t\t[behind 2]\t2026-01-01 00:00:02 +0000\n",
        )),
        Err(GitChildError::TimedOut),
    ]
    .into_iter();
    let actual = list_with_git(
        Some(Path::new(CHECKOUT)),
        &HashMap::new(),
        move |_, _, _| commands.next().expect("only the three Git reads"),
    )
    .await;
    assert_eq!(
        actual,
        (
            StatusCode::OK,
            json!({
                "current_branch": null,
                "branches": [{"name": "incoming", "is_current": false, "is_remote": false,
                    "ahead": 0, "behind": 2, "last_commit_date": "2026-01-01 00:00:02 +0000",
                    "worktree_id": null}]
            })
        )
    );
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
async fn src_4387_branches_enclosing_repository_uses_admitted_start() {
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
    let branch_date = git(
        enclosing.path(),
        &["show", "--no-show-signature", "-s", "--format=%ci"],
    );
    let mut expected = response(recorded!("confined_branches_enclosing_git_repo"));
    expected.1["branches"][0]["last_commit_date"] = json!(
        std::str::from_utf8(&branch_date)
            .expect("fixture commit date")
            .trim()
    );
    let before_refs = git(enclosing.path(), &["show-ref"]);
    let before_status = git(enclosing.path(), &["status", "--porcelain"]);
    assert_eq!(
        list_branches(Some(&checkout), &HashMap::new()).await,
        expected
    );
    assert_eq!(git(enclosing.path(), &["show-ref"]), before_refs);
    assert_eq!(
        git(enclosing.path(), &["status", "--porcelain"]),
        before_status
    );

    git(enclosing.path(), &["checkout", "--detach", "HEAD"]);
    expected.1["current_branch"] = json!("");
    expected.1["branches"][0]["is_current"] = json!(false);
    assert_eq!(
        list_branches(Some(&checkout), &HashMap::new()).await,
        expected
    );
}
