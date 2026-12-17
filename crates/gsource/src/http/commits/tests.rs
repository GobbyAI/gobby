use std::path::PathBuf;

use gobby_core::git_child::GitExit;

use super::*;

const FORMAT: &str = "--format=%H\t%h\t%s\t%an\t%aI";
const CHECKOUT: &str = "/synthetic/admitted/checkout";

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

struct Case {
    branch: String,
    limit: Option<String>,
    status: StatusCode,
    body: Value,
}

fn case(recording: &str) -> Case {
    let row: Value = serde_json::from_str(recording).expect("SRC corpus case");
    let request = &row["request"];
    let branch = request["path"]
        .as_str()
        .and_then(|path| path.strip_prefix("/api/source-control/branches/"))
        .and_then(|path| path.strip_suffix("/commits"))
        .expect("branch commits route");
    let status = row["response"]["status"].as_u64().expect("recorded status");
    Case {
        branch: branch.into(),
        limit: request["query"]["limit"].as_str().map(str::to_owned),
        status: StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
            .expect("valid HTTP status"),
        body: row["response"]["body"].clone(),
    }
}

fn recorded_git_stdout(body: &Value) -> Vec<u8> {
    let commits = body["commits"].as_array().expect("commit list");
    let mut output = String::new();
    for commit in commits {
        let [sha, short, message, author, date] = ["sha", "short_sha", "message", "author", "date"]
            .map(|key| commit[key].as_str().expect("recorded commit field"));
        // The corpus normalizes the Git ISO-8601 UTC suffix to Z.
        let date = date.strip_suffix('Z').expect("recorded UTC date");
        output.push_str(&format!(
            "{sha}\t{short}\t{message}\t{author}\t{date}+00:00\n"
        ));
    }
    output.into_bytes()
}

fn normalize_dates(body: &mut Value) {
    if let Some(commits) = body["commits"].as_array_mut() {
        for commit in commits {
            if let Some(date) = commit["date"]
                .as_str()
                .and_then(|date| date.strip_suffix("+00:00"))
            {
                commit["date"] = json!(format!("{date}Z"));
            }
        }
    }
}

fn output(status: i32, stdout: Vec<u8>) -> Result<GitOutput, GitChildError> {
    Ok(GitOutput {
        status: GitExit::Code(status),
        stdout,
        stderr: Vec::new(),
    })
}

#[tokio::test]
async fn src_4348_commits_recorded_successes_preserve_argv_and_rows() {
    for (recording, max_count) in [
        (recorded!("http_commits_default_limit"), "--max-count=20"),
        (recorded!("http_commits_slash_branch"), "--max-count=20"),
        (recorded!("http_commits_limit_max"), "--max-count=100"),
    ] {
        let case = case(recording);
        let branch = case.branch.clone();
        let stdout = recorded_git_stdout(&case.body);
        let (status, mut body) = list_with_git(
            Some(Path::new(CHECKOUT)),
            &case.branch,
            case.limit.as_deref(),
            move |root, args, timeout| {
                assert_eq!(root, Path::new(CHECKOUT));
                assert_eq!(timeout, Duration::from_secs(15));
                assert_eq!(
                    args,
                    ["log", "--no-show-signature", &branch, max_count, FORMAT].map(OsString::from)
                );
                output(0, stdout)
            },
        )
        .await;
        normalize_dates(&mut body);
        assert_eq!((status, body), (case.status, case.body));
    }
}

#[tokio::test]
async fn src_4348_commits_recorded_validation_rejects_before_git() {
    for recording in [
        recorded!("http_commits_invalid_ref"),
        recorded!("http_commits_limit_zero"),
        recorded!("http_commits_limit_over_max"),
    ] {
        let case = case(recording);
        let actual = list_with_git(
            Some(Path::new(CHECKOUT)),
            &case.branch,
            case.limit.as_deref(),
            |_, _, _| panic!("invalid input must never call Git"),
        )
        .await;
        assert_eq!(actual, (case.status, case.body));
    }
}

#[tokio::test]
async fn src_4348_commits_invalid_limit_and_option_like_ref_are_rejected() {
    let failed = list_with_git(
        Some(Path::new(CHECKOUT)),
        "trunk",
        Some("NaN"),
        |_, _, _| panic!("invalid query must never call Git"),
    )
    .await;
    assert_eq!(
        failed,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":[{
                "type": "int_parsing", "loc": ["query", "limit"],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": "NaN"
            }]})
        )
    );
    for (raw, error_type, message, context) in [
        (
            "9".repeat(50),
            "less_than_equal",
            "Input should be less than or equal to 100",
            Some(json!({"le": 100})),
        ),
        (
            format!("-{}", "9".repeat(50)),
            "greater_than_equal",
            "Input should be greater than or equal to 1",
            Some(json!({"ge": 1})),
        ),
        (
            "9".repeat(4301),
            "int_parsing_size",
            "Unable to parse input string as an integer, exceeded maximum size",
            None,
        ),
    ] {
        let actual = list_with_git(Some(Path::new(CHECKOUT)), "trunk", Some(&raw), |_, _, _| {
            panic!("out-of-range input must never call Git")
        })
        .await;
        let mut detail =
            json!({"type": error_type, "loc": ["query", "limit"], "msg": message, "input": raw});
        if let Some(context) = context {
            detail["ctx"] = context;
        }
        assert_eq!(
            actual,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": [detail]})
            )
        );
    }
    let failed = list_with_git(Some(Path::new(CHECKOUT)), "--all", None, |_, _, _| {
        panic!("option-like refs must never call Git")
    })
    .await;
    assert_eq!(
        failed,
        (
            StatusCode::BAD_REQUEST,
            json!({"detail": "Invalid git ref for branch_name: '--all'"})
        )
    );
}

#[tokio::test]
async fn src_4348_commits_unknown_branch_and_git_failure_return_empty() {
    let case = case(recorded!("http_commits_unknown_branch"));
    let actual = list_with_git(
        Some(Path::new(CHECKOUT)),
        &case.branch,
        case.limit.as_deref(),
        |_, _, _| output(128, b"partial output".to_vec()),
    )
    .await;
    assert_eq!(actual, (case.status, case.body.clone()));
    for failure in [GitChildError::SpawnFailed, GitChildError::TimedOut] {
        let actual = list_with_git(Some(Path::new(CHECKOUT)), "trunk", None, |_, _, _| {
            Err(failure)
        })
        .await;
        assert_eq!(actual, (case.status, case.body.clone()));
    }
}

#[tokio::test]
async fn src_4348_commits_missing_checkout_returns_empty_without_git() {
    let actual = list_with_git(None, "trunk", None, |_, _, _| {
        panic!("no admitted checkout must never call Git")
    })
    .await;
    assert_eq!(actual, (StatusCode::OK, json!({"commits": []})));
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = run_git(
        root,
        &args.iter().map(OsString::from).collect::<Vec<_>>(),
        None,
        Duration::from_secs(10),
    )
    .expect("fixture Git invocation");
    assert_eq!(
        output.status,
        GitExit::Code(0),
        "fixture command {args:?}: {:?}",
        output.stderr
    );
    output.stdout
}

#[tokio::test]
async fn src_4348_commits_enclosing_repository_uses_admitted_start_directory() {
    let case = case(recorded!("confined_commits_enclosing_git_repo"));
    let enclosing = tempfile::tempdir().expect("fixture directory");
    let checkout: PathBuf = enclosing.path().join("admitted-subfolder");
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
            "--date=2023-11-14T22:13:20+00:00",
            "-m",
            "Initial commit",
        ],
    );
    std::fs::create_dir(&checkout).expect("plain admitted directory");
    let before_refs = git(enclosing.path(), &["show-ref"]);
    let before_status = git(enclosing.path(), &["status", "--porcelain"]);
    let (status, mut body) =
        list_branch_commits(Some(&checkout), &case.branch, case.limit.as_deref()).await;
    let sha = git(enclosing.path(), &["rev-parse", "HEAD"]);
    let short = git(enclosing.path(), &["rev-parse", "--short", "HEAD"]);
    let mut expected = case.body;
    expected["commits"][0]["sha"] = json!(std::str::from_utf8(&sha).expect("fixture SHA").trim());
    expected["commits"][0]["short_sha"] = json!(
        std::str::from_utf8(&short)
            .expect("fixture short SHA")
            .trim()
    );
    normalize_dates(&mut body);
    assert_eq!((status, body), (case.status, expected));
    assert_eq!(git(enclosing.path(), &["show-ref"]), before_refs);
    assert_eq!(
        git(enclosing.path(), &["status", "--porcelain"]),
        before_status
    );
}
