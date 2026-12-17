use gobby_core::git_child::{GitExit, run_git};

use super::*;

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
    base: Option<String>,
    head: Option<String>,
    expected: (StatusCode, Value),
}

fn case(recording: &str) -> Case {
    let case: Value = serde_json::from_str(recording).expect("SRC diff corpus case");
    let query = &case["request"]["query"];
    let response = &case["response"];
    let status = response["status"].as_u64().expect("recorded status");
    let status = StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
        .expect("valid HTTP status");
    Case {
        base: query["base"].as_str().map(str::to_owned),
        head: query["head"].as_str().map(str::to_owned),
        expected: (status, response["body"].clone()),
    }
}

fn output(status: i32, stdout: &str) -> GitOutput {
    GitOutput {
        status: GitExit::Code(status),
        stdout: stdout.as_bytes().to_vec(),
        stderr: b"synthetic Git diagnostic".to_vec(),
    }
}

fn assert_argv(args: &[OsString], option: Option<&str>, range: &str) {
    let expected: Vec<_> = ["diff", "--no-ext-diff", "--no-textconv"]
        .into_iter()
        .chain(option)
        .chain([range, "--"])
        .map(OsString::from)
        .collect();
    assert_eq!(args, expected);
}

#[tokio::test]
async fn src_4431_diff_recorded_three_dot_fields_and_argv() {
    let case = case(recorded!("http_diff_diverged_branches"));
    let body = &case.expected.1;
    let mut commands = [
        (
            Some("--stat"),
            body["diff_stat"].as_str().expect("stat").to_owned(),
        ),
        (
            Some("--name-status"),
            "A\tsynthetic/change.txt\n".to_owned(),
        ),
        (None, body["patch"].as_str().expect("patch").to_owned()),
    ]
    .into_iter();
    let actual = diff_with_git(
        Some(Path::new(CHECKOUT)),
        case.base.as_deref(),
        case.head.as_deref(),
        move |root, args, timeout| {
            let (option, stdout) = commands.next().expect("only the three Git reads");
            assert_eq!(root, Path::new(CHECKOUT));
            assert_eq!(timeout, Duration::from_secs(30));
            assert_argv(args, option, "trunk...synthetic-side");
            Ok(output(0, &stdout))
        },
    )
    .await;
    assert_eq!(actual, case.expected);
}

#[tokio::test]
async fn src_4431_diff_truncates_at_recorded_multibyte_character_limit() {
    let case = case(recorded!("http_diff_patch_truncated_multibyte"));
    let body = &case.expected.1;
    let patch = body["patch"].as_str().expect("patch");
    assert_eq!(patch.chars().count(), 100_000);
    assert!(patch.len() > 100_000);
    let mut stdout = [
        body["diff_stat"].as_str().expect("stat").to_owned(),
        "A\tsynthetic/large.txt\n".to_owned(),
        format!("{patch}é追加"),
    ]
    .into_iter();
    let actual = diff_with_git(
        Some(Path::new(CHECKOUT)),
        case.base.as_deref(),
        case.head.as_deref(),
        move |_, _, _| Ok(output(0, &stdout.next().expect("only the three Git reads"))),
    )
    .await;
    assert_eq!(actual.0, case.expected.0);
    assert_eq!(actual.1["diff_stat"], body["diff_stat"]);
    assert_eq!(actual.1["files"], body["files"]);
    assert!(
        actual.1["patch"] == body["patch"],
        "truncated patch differs from the recording"
    );
}

#[tokio::test]
async fn src_4431_diff_ref_validation_precedes_git_and_missing_checkout() {
    for recording in [
        recorded!("http_diff_invalid_ref"),
        recorded!("http_diff_unknown_project"),
    ] {
        let case = case(recording);
        let actual = diff_with_git(
            None,
            case.base.as_deref(),
            case.head.as_deref(),
            |_, _, _| panic!("invalid ref or absent admitted checkout must never call Git"),
        )
        .await;
        assert_eq!(actual, case.expected);
    }
    let actual = diff_with_git(
        Some(Path::new(CHECKOUT)),
        None,
        Some("--stat"),
        |_, _, _| panic!("option-like head must never call Git"),
    )
    .await;
    assert_eq!(
        actual,
        (
            StatusCode::BAD_REQUEST,
            json!({"detail": "Invalid git ref for head: '--stat'"})
        )
    );
}

#[tokio::test]
async fn src_4431_diff_unknown_and_default_refs_ignore_nonzero_output() {
    for (recording, range) in [
        (recorded!("http_diff_default_base_absent"), "main...HEAD"),
        (
            recorded!("http_diff_unknown_refs"),
            "synthetic-nobase...synthetic-nohead",
        ),
    ] {
        let case = case(recording);
        let mut options = [Some("--stat"), Some("--name-status"), None].into_iter();
        let actual = diff_with_git(
            Some(Path::new(CHECKOUT)),
            case.base.as_deref(),
            case.head.as_deref(),
            move |_, args, _| {
                assert_argv(
                    args,
                    options.next().expect("only the three Git reads"),
                    range,
                );
                Ok(output(128, "ignored partial stdout"))
            },
        )
        .await;
        assert_eq!(actual, case.expected);
    }
}

#[tokio::test]
async fn src_4431_diff_maps_child_errors_to_fixed_responses() {
    for (failure, status, detail) in [
        (
            GitChildError::TimedOut,
            StatusCode::GATEWAY_TIMEOUT,
            "Diff computation timed out",
        ),
        (
            GitChildError::SpawnFailed,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to compute diff",
        ),
    ] {
        let mut commands = [Ok(output(0, "completed diff stat")), Err(failure)].into_iter();
        let actual = diff_with_git(Some(Path::new(CHECKOUT)), None, None, move |_, _, _| {
            commands.next().expect("failed Git read stops the sequence")
        })
        .await;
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
async fn src_4431_diff_enclosing_repository_reads_without_writes() {
    let case = case(recorded!("confined_diff_enclosing_git_repo"));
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
    let expected_start = checkout.clone();
    let actual = diff_with_git(
        Some(&checkout),
        case.base.as_deref(),
        case.head.as_deref(),
        move |root, args, timeout| {
            assert_eq!(root, expected_start);
            let output =
                run_git_in_c_locale(root, args, timeout).expect("Git can discover enclosing repo");
            assert_eq!(
                output.status,
                GitExit::Code(0),
                "valid main ref must resolve from subfolder"
            );
            Ok(output)
        },
    )
    .await;
    assert_eq!(actual, case.expected);
    assert_eq!(
        get_diff(Some(&checkout), case.base.as_deref(), case.head.as_deref()).await,
        case.expected
    );
    assert_eq!(git(enclosing.path(), &["show-ref"]), before_refs);
    assert_eq!(
        git(enclosing.path(), &["status", "--porcelain"]),
        before_status
    );
}
