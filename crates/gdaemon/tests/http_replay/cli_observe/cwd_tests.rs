//! The sealed CLI observer runs a case in the cwd fixture it names, as the Python recorder does
//! (`tests/contracts/test_recorder_v3_cli_fixtures.py` and `test_cli_send_policy.py`).
//!
//! The fixture names and the `git` fixture's commit come from the shared
//! `tests/contracts/cli_cwd_fixtures.json`. Each probe is a POSIX `sh` script that uses only
//! shell builtins, so it runs whatever `PATH` the observer gives it.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

use sha2::{Digest, Sha256};

use super::super::cli_send_policy::{
    ARCHIVE_KEY, PLAN_KEY, POLICY_PATH, SendRoots, check_cli_send, load_cli_policy,
};
use super::super::corpus::{Case, parse_case};
use super::super::v3_case;
#[cfg(unix)]
use super::super::{PROBE_RUN_DATABASE_URL, Transports, observe, open_window};
use super::cwd::{CWD_FIXTURES_PATH, archive_fixture, case_cwd, git_fixture, plan_fixture};

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
#[cfg(unix)]
const TARGET_URL: &str = "http://127.0.0.1:39119";

fn fixtures() -> Value {
    let text = std::fs::read_to_string(CWD_FIXTURES_PATH).expect("read the cwd fixture file");
    serde_json::from_str(&text).expect("the cwd fixture file is JSON")
}

/// Writes an executable `gobby` stand-in named `name` under `dir` with `body` as its script.
#[cfg(unix)]
fn probe(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

#[cfg(unix)]
fn transports_for(gobby: PathBuf) -> Transports {
    let mut transports = Transports::recorded();
    transports.gobby = gobby;
    transports.cli_daemon_url = Some(TARGET_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    transports
}

/// The recorded `schema --help` cli case with `cwd` as its invocation's cwd fixture.
fn case_with_cwd(cwd: Value) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["invocation"]["cwd"] = cwd;
    parse_case(&value).expect("the cli case with a cwd fixture loads")
}

#[test]
#[cfg(unix)]
fn a_declared_transcript_archive_has_the_shared_gzip_bytes() {
    let mut case = case_with_cwd(json!("scratch"));
    let Some(invocation) = case.invocation.as_mut() else {
        panic!("the CLI case has no invocation");
    };
    invocation["transcript_archive"] = json!("cli-fixture-transcript");
    let dir = tempfile::tempdir().expect("probe directory");
    let binary = probe(
        dir.path(),
        "transcript-probe",
        "exec /usr/bin/od -An -v -tx1 \"$GOBBY_HOME/session_transcripts/cli-fixture-transcript.jsonl.gz\"",
    );
    let result =
        super::run_sealed_with_database(&case, &binary, TARGET_URL, Some(PROBE_RUN_DATABASE_URL));
    assert!(
        result.is_ok(),
        "the transcript fixture was refused: {result:?}"
    );
    let response = result.expect("sealed replay").response;
    assert_eq!(response["exit"], 0, "{response}");
    let data: Vec<u8> = response["stdout"]
        .as_str()
        .expect("hex output")
        .split_whitespace()
        .map(|byte| u8::from_str_radix(byte, 16).expect("encoded gzip byte"))
        .collect();
    assert_eq!(
        format!("{:x}", Sha256::digest(data)),
        fixtures()["transcript_archive"]["variants"]["cli-fixture-transcript"]["sha256"]
            .as_str()
            .expect("shared gzip digest")
    );
}

#[test]
#[cfg(unix)]
fn invalid_transcript_archive_variants_are_refused() {
    let mut case = case_with_cwd(json!("scratch"));
    let dir = tempfile::tempdir().expect("probe directory");
    let binary = probe(dir.path(), "transcript-tripwire", "exit 99");
    for variant in [
        json!("not-listed"),
        json!("../outside"),
        json!(3),
        json!(null),
    ] {
        case.invocation.as_mut().expect("CLI invocation")["transcript_archive"] = variant;
        let result = super::run_sealed_with_database(
            &case,
            &binary,
            TARGET_URL,
            Some(PROBE_RUN_DATABASE_URL),
        );
        let error = result.expect_err("an undeclared variant must be refused");
        let detail = error.to_string();
        assert!(
            detail.contains("transcript_archive") && detail.contains("variant"),
            "{detail}"
        );
    }
}

#[test]
fn transcript_fixture_stages_the_shared_gzip_and_refuses_invalid_variants() {
    let home = tempfile::tempdir().expect("fixture home");
    for variant in [
        json!("not-listed"),
        json!("../outside"),
        json!(3),
        Value::Null,
    ] {
        let invocation = json!({"transcript_archive": variant});
        let error = super::cwd::stage_transcript_archive(home.path(), &invocation)
            .expect_err("invalid transcript fixture");
        assert!(error.contains("transcript_archive") && error.contains("variant"));
    }
    assert!(
        home.path()
            .read_dir()
            .expect("fixture home entries")
            .next()
            .is_none()
    );
    let name = "cli-fixture-transcript";
    super::cwd::stage_transcript_archive(home.path(), &json!({"transcript_archive": name}))
        .expect("stage transcript fixture");
    let spec = &fixtures()["transcript_archive"];
    let directory = spec["dir"].as_str().expect("fixture directory");
    let gzip = std::fs::read(home.path().join(directory).join(format!("{name}.jsonl.gz")))
        .expect("fixture gzip bytes");
    let expected = spec["variants"][name]["sha256"]
        .as_str()
        .expect("fixture digest");
    assert_eq!(format!("{:x}", Sha256::digest(gzip)), expected);
}

/// The archive directory the shared fixture file names under the sealed home.
#[cfg(unix)]
fn transcript_dir(home: &Path) -> PathBuf {
    let dir = fixtures()["transcript_archive"]["dir"]
        .as_str()
        .expect("transcript archive dir")
        .to_owned();
    home.join(dir)
}

#[cfg(unix)]
fn stage_transcript(home: &Path) -> Result<(), String> {
    let invocation = json!({"transcript_archive": "cli-fixture-transcript"});
    super::cwd::stage_transcript_archive(home, &invocation)
}

#[test]
#[cfg(unix)]
fn a_transcript_archive_directory_symlink_is_refused() {
    let home = tempfile::tempdir().expect("sealed home");
    let outside = tempfile::tempdir().expect("outside directory");
    std::os::unix::fs::symlink(outside.path(), transcript_dir(home.path()))
        .expect("fixture symlink");
    let result = stage_transcript(home.path());
    assert!(
        matches!(&result, Err(detail) if detail.contains("sealed CLI home")),
        "a symlinked archive directory was staged: {result:?}"
    );
    assert_eq!(
        std::fs::read_dir(outside.path()).expect("outside").count(),
        0
    );
}

#[test]
#[cfg(unix)]
fn a_transcript_archive_file_symlink_is_refused() {
    let home = tempfile::tempdir().expect("sealed home");
    let outside = tempfile::tempdir().expect("outside directory");
    let target = outside.path().join("target.jsonl.gz");
    std::fs::write(&target, b"outside").expect("outside file");
    let dir = transcript_dir(home.path());
    std::fs::create_dir(&dir).expect("archive dir");
    std::os::unix::fs::symlink(&target, dir.join("cli-fixture-transcript.jsonl.gz"))
        .expect("fixture symlink");
    let result = stage_transcript(home.path());
    assert!(
        matches!(&result, Err(detail) if detail.contains("sealed CLI home")),
        "a symlinked archive file was staged: {result:?}"
    );
    assert_eq!(std::fs::read(&target).expect("outside file"), b"outside");
}

#[test]
#[cfg(unix)]
fn a_declared_aged_build_folder_has_the_shared_bytes_and_times() {
    let mut case = case_with_cwd(json!("scratch"));
    case.invocation.as_mut().expect("CLI invocation")["aged_build_cache"] =
        json!("cli-fixture-stale");
    let dir = tempfile::tempdir().expect("probe directory");
    let binary = probe(
        dir.path(),
        "build-age-probe",
        r#"exec python3 -c 'from pathlib import Path
import os
folder = Path(os.environ["GOBBY_HOME"]) / "cache/sandbox/cargo-target/cli-fixture-stale"
file = folder / "build.txt"
print(file.stat().st_mtime_ns, folder.stat().st_mtime_ns)
print(file.read_text(), end="")'"#,
    );
    let result =
        super::run_sealed_with_database(&case, &binary, TARGET_URL, Some(PROBE_RUN_DATABASE_URL));
    assert!(result.is_ok(), "the build fixture was refused: {result:?}");
    let response = result.expect("sealed replay").response;
    assert_eq!(response["exit"], 0, "{response}");
    let spec = &fixtures()["aged_build_cache"];
    let mtime = spec["mtime"].as_u64().expect("shared mtime") * 1_000_000_000;
    let body = spec["variants"]["cli-fixture-stale"]["text"]
        .as_str()
        .expect("shared file content");
    assert_eq!(response["stdout"], format!("{mtime} {mtime}\n{body}"));
}

#[test]
fn invalid_aged_build_variants_are_refused() {
    for variant in [
        json!("not-listed"),
        json!("../outside"),
        json!(3),
        json!(null),
    ] {
        let detail = invocation_refusal(json!({"argv": ["status"], "aged_build_cache": variant}))
            .expect("an undeclared build fixture must be refused");
        assert!(
            detail.contains("aged_build_cache") && detail.contains("variant"),
            "{detail}"
        );
    }
}

#[test]
fn aged_build_fixture_stages_the_shared_bytes_and_times_and_refuses_invalid_variants() {
    let home = tempfile::tempdir().expect("fixture home");
    for variant in [
        json!("not-listed"),
        json!("../outside"),
        json!(3),
        Value::Null,
    ] {
        let invocation = json!({"aged_build_cache": variant});
        let error = super::cwd::stage_aged_build_cache(home.path(), &invocation)
            .expect_err("invalid cache fixture");
        assert!(error.contains("aged_build_cache") && error.contains("variant"));
    }
    assert!(
        home.path()
            .read_dir()
            .expect("fixture home entries")
            .next()
            .is_none()
    );
    let name = "cli-fixture-stale";
    super::cwd::stage_aged_build_cache(home.path(), &json!({"aged_build_cache": name}))
        .expect("stage cache fixture");
    let spec = &fixtures()["aged_build_cache"];
    let variant = &spec["variants"][name];
    let folder = home
        .path()
        .join(spec["dir"].as_str().expect("fixture directory"))
        .join(name);
    let file = folder.join(variant["file"].as_str().expect("fixture filename"));
    assert_eq!(
        std::fs::read_to_string(&file).expect("fixture bytes"),
        variant["text"].as_str().expect("fixture text")
    );
    let expected = std::time::UNIX_EPOCH
        + std::time::Duration::from_secs(spec["mtime"].as_u64().expect("fixture mtime"));
    for path in [&file, &folder] {
        assert_eq!(
            path.metadata()
                .expect("fixture metadata")
                .modified()
                .expect("fixture mtime"),
            expected
        );
    }
}

/// The policy's refusal of a `status` case whose invocation names `cwd`, or `None`.
fn policy_refusal(cwd: Value) -> Option<String> {
    invocation_refusal(json!({"argv": ["status"], "stdin": null, "cwd": cwd}))
}

/// The policy's refusal of a `status` case whose invocation names `cwd` and the archive
/// variant `archive`, or `None`.
fn archive_refusal(cwd: Value, archive: Value) -> Option<String> {
    let mut invocation = json!({"argv": ["status"], "stdin": null, "cwd": cwd});
    invocation[ARCHIVE_KEY] = archive;
    invocation_refusal(invocation)
}

/// The policy's refusal of a `status` case with `invocation`, or `None`.
fn invocation_refusal(invocation: Value) -> Option<String> {
    let dir = tempfile::tempdir().expect("sandbox");
    let (home, run_cwd) = (dir.path().join("home"), dir.path().join("cwd"));
    for directory in [&home, &run_cwd] {
        std::fs::create_dir(directory).expect("sandbox directory");
    }
    let policy = load_cli_policy(Path::new(POLICY_PATH)).expect("the shipped policy loads");
    let case = json!({
        "name": "cli_probe_case",
        "ledger_key": "CLI gobby status",
        "invocation": invocation,
        "side_effects": [],
    });
    let roots = SendRoots {
        home: &home,
        cwd: &run_cwd,
        database_url: "",
    };
    check_cli_send(&case, &roots, &policy)
        .err()
        .map(|refused| refused.to_string())
}

/// The HEAD commit of the repository at exactly `directory`, or "" when it is none.
fn git_head(directory: &Path) -> String {
    let Some(parent) = directory.parent() else {
        return String::new();
    };
    let done = Command::new("git")
        .args(["rev-parse", "--show-toplevel", "HEAD"])
        .current_dir(directory)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CEILING_DIRECTORIES", parent)
        .output();
    let Ok(done) = done else {
        return String::new();
    };
    let stdout = String::from_utf8_lossy(&done.stdout).into_owned();
    let lines: Vec<&str> = stdout.split_whitespace().collect();
    let top = lines
        .first()
        .and_then(|top| Path::new(top).canonicalize().ok());
    if !done.status.success() || lines.len() != 2 || top != directory.canonicalize().ok() {
        return String::new();
    }
    lines[1].to_owned()
}

#[test]
fn the_policy_admits_each_cwd_fixture_the_fixture_file_lists() {
    let listed = fixtures()["fixtures"].clone();
    let names = listed
        .as_array()
        .expect("the fixture file lists its fixtures");
    assert!(!names.is_empty(), "the fixture file lists no cwd fixture");
    for name in names {
        assert_eq!(
            policy_refusal(name.clone()),
            None,
            "the policy refuses the cwd fixture {name}"
        );
    }
}

#[test]
fn a_cwd_that_names_no_fixture_is_refused() {
    let values = [
        json!("home"),
        json!("/tmp"),
        json!("../git"),
        json!(["git"]),
        json!(1),
        Value::Null,
    ];
    for cwd in values {
        let refused = policy_refusal(cwd.clone()).unwrap_or_default();
        assert!(
            refused.contains("cwd fixture"),
            "a cwd of {cwd} is not refused as an unknown cwd fixture: {refused:?}"
        );
    }
}

#[test]
fn the_git_fixture_is_a_fresh_repo_under_the_home_at_the_shared_head() {
    let spec = fixtures()["git"].clone();
    let head = spec["head"]
        .as_str()
        .expect("the git fixture pins its head");
    let dir = spec["dir"]
        .as_str()
        .expect("the git fixture names its directory");
    let sandbox = tempfile::tempdir().expect("sandbox");
    let home = sandbox.path().canonicalize().expect("canonical home");
    let built = git_fixture(&home, "cli_probe_git_cwd").expect("the git fixture builds");
    assert_eq!(
        built,
        home.join(dir).join("cli_probe_git_cwd"),
        "the git fixture is not the case's directory under the home"
    );
    assert_eq!(
        git_head(&built),
        head,
        "the git fixture is not the shared commit"
    );
    std::fs::write(built.join("left-over.txt"), "an earlier run's write\n").expect("left over");
    let again = git_fixture(&home, "cli_probe_git_cwd").expect("the git fixture rebuilds");
    assert!(
        !again.join("left-over.txt").exists(),
        "a rebuilt git fixture kept an earlier run's file"
    );
    assert_eq!(git_head(&again), head);
}

#[tokio::test]
#[cfg(unix)]
async fn a_git_cwd_case_runs_in_its_fresh_fixture_repo_under_the_sealed_home() {
    let case = case_with_cwd(json!("git"));
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(
        dir.path(),
        "gobby-cwd-probe",
        concat!(
            "printf 'cwd=%s\\n' \"$PWD\"\n",
            "if [ -d .git ]; then printf 'git=yes\\n'; else printf 'git=no\\n'; fi\n",
            "case \"$PWD\" in \"$HOME\"/*) printf 'under=home\\n' ;; ",
            "*) printf 'under=elsewhere\\n' ;; esac\n",
        ),
    ));
    let home = tempfile::tempdir().expect("home");
    let outcome = observe(&case, home.path(), &open_window(), &transports).await;
    assert!(
        outcome.is_ok(),
        "a git cwd case is not observed: {:?}",
        outcome.as_ref().err().map(ToString::to_string)
    );
    let observed = outcome.expect("checked above");
    assert_eq!(
        observed.response["stdout"],
        json!("cwd=@root:cwd@\ngit=yes\nunder=home\n"),
        "the child does not run in a git fixture under its sealed home"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_project_cwd_case_is_refused_by_a_replay_with_no_family_project() {
    let case = case_with_cwd(json!("project"));
    let dir = tempfile::tempdir().expect("probe dir");
    let marker = dir.path().join("ran");
    let transports = transports_for(probe(
        dir.path(),
        "gobby-marker-probe",
        &format!(": > '{}'\n", marker.display()),
    ));
    let home = tempfile::tempdir().expect("home");
    let outcome = observe(&case, home.path(), &open_window(), &transports).await;
    assert!(
        !marker.exists(),
        "the observer ran a project cwd case with no family project"
    );
    let message = outcome
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(
        message.contains(&case.name) && message.contains("family project"),
        "the refusal names neither the case nor the missing family project: {message:?}"
    );
}

#[test]
#[cfg(unix)]
fn a_checkout_cwd_without_a_seeded_checkout_is_refused() {
    let case = case_with_cwd(json!("checkout"));
    let dir = tempfile::tempdir().expect("probe dir");
    let binary = probe(dir.path(), "gobby-checkout-marker", "exit 0\n");
    let outcome =
        super::run_sealed_with_database(&case, &binary, TARGET_URL, Some(PROBE_RUN_DATABASE_URL));
    let message = outcome
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(
        message.contains(&case.name) && message.contains("no seeded checkout"),
        "the refusal must name the missing seeded checkout: {message:?}"
    );
}

#[test]
#[cfg(not(unix))]
fn a_checkout_link_fixture_is_refused_before_staging_the_checkout() {
    let mut case = case_with_cwd(json!("checkout"));
    case.cli_seed = vec![
        json!({"project": {}}),
        json!({"symlink": {"path": "nested/link", "target": "fixture.txt"}}),
    ];
    let home = tempfile::tempdir().expect("home");
    let checkout = tempfile::tempdir().expect("checkout");
    let refused = case_cwd(&case, home.path(), checkout.path()).expect_err("Unix link fixture");
    assert!(refused.contains("checkout link fixtures require Unix"));
    assert!(
        checkout
            .path()
            .read_dir()
            .expect("checkout entries")
            .next()
            .is_none()
    );
}

#[test]
#[cfg(unix)]
fn a_real_cli_reads_the_replay_seed_from_its_checkout() {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["ledger_key"] = json!("CLI gobby skills validate");
    value["invocation"] = json!({
        "argv": ["skills", "validate", "@root:cwd@/fixture/SKILL.md"],
        "cwd": "checkout"
    });
    value["seed"] = json!([{"file": {
        "path": "fixture/SKILL.md",
        "text": "---\nname: fixture\ndescription: Inspect the orchard.\n---\nCheck the trees.\n",
        "mtime": "2026-01-01T00:00:00Z"
    }}]);
    let ordered = super::super::corpus_pilot::V3_KEY_ORDER
        .into_iter()
        .filter_map(|key| value.get(key).map(|item| (key.to_owned(), item.clone())))
        .collect();
    let case = parse_case(&Value::Object(ordered)).expect("the seeded CLI case loads");
    let binary = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.venv/bin/gobby"
    ));
    let outcome =
        super::run_sealed_with_database(&case, binary, TARGET_URL, Some(PROBE_RUN_DATABASE_URL));
    assert!(
        outcome.is_ok(),
        "the seeded checkout was refused: {:?}",
        outcome.as_ref().err()
    );
    let response = outcome.expect("checked above").response;
    assert_eq!(response["exit"], 0, "the seeded CLI failed: {response}");
    assert!(
        response["stdout"]
            .as_str()
            .is_some_and(|text| text.contains("Valid: fixture")),
        "the CLI did not validate the seeded file: {response}"
    );
}

#[test]
fn replay_pins_the_checkout_marker_bytes_and_mtime() {
    let fixture = fixtures();
    let spec = &fixture["checkout"];
    let probe = &spec["marker_probe"];
    let mut case = case_with_cwd(json!("checkout"));
    case.name = probe["case_name"].as_str().expect("case name").to_owned();
    case.cli_seed = vec![json!({"project": {"policy": probe["policy"]}})];
    let home = tempfile::tempdir().expect("home");
    let checkout = tempfile::tempdir().expect("checkout");
    let cwd = case_cwd(&case, home.path(), checkout.path()).expect("seeded cwd");
    let marker = cwd.join(".gobby/project.json");
    assert_eq!(
        std::fs::read(&marker).expect("marker bytes"),
        probe["text"].as_str().expect("expected bytes").as_bytes()
    );
    let actual = marker
        .metadata()
        .expect("marker metadata")
        .modified()
        .expect("marker mtime")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("marker mtime follows the epoch");
    let expected = time::OffsetDateTime::parse(
        spec["marker_mtime"].as_str().expect("expected mtime"),
        &time::format_description::well_known::Rfc3339,
    )
    .expect("parse expected mtime");
    assert_eq!(
        actual,
        std::time::Duration::try_from(expected - time::OffsetDateTime::UNIX_EPOCH)
            .expect("expected system duration")
    );
}

#[test]
fn the_last_ordinary_checkout_seed_sets_the_bytes_and_mtime() {
    let mut case = case_with_cwd(json!("checkout"));
    let mtime = "2026-01-02T03:04:05Z";
    case.cli_seed = vec![
        json!({"project": {}}),
        json!({"file": {"path": "nested/seed", "text": "previous contents", "mtime": "2026-01-01T00:00:00Z"}}),
        json!({"file": {"path": "nested/seed", "text": "last", "mtime": mtime}}),
    ];
    let home = tempfile::tempdir().expect("home");
    let checkout = tempfile::tempdir().expect("checkout");
    let cwd = case_cwd(&case, home.path(), checkout.path()).expect("seeded cwd");
    let file = cwd.join("nested/seed");
    assert_eq!(std::fs::read_to_string(&file).expect("seed bytes"), "last");
    let expected =
        time::OffsetDateTime::parse(mtime, &time::format_description::well_known::Rfc3339)
            .expect("expected mtime");
    assert_eq!(
        file.metadata()
            .expect("seed metadata")
            .modified()
            .expect("seed mtime"),
        std::time::SystemTime::from(expected)
    );
}

#[cfg(unix)]
fn directory_vectors() -> Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/cli_directory_capture_vectors.json"
    )))
    .expect("directory capture vectors")
}

#[cfg(unix)]
async fn observe_directory_probe(vectors: &Value, effects: Vec<Value>) -> Vec<Value> {
    let mut case = case_with_cwd(json!("git"));
    case.side_effects = effects;
    let script = vectors["script"]
        .as_array()
        .expect("probe lines")
        .iter()
        .map(|line| line.as_str().expect("probe line"))
        .collect::<Vec<_>>()
        .join("\n");
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(dir.path(), "gobby-directory-probe", &script));
    let observed = observe(&case, dir.path(), &open_window(), &transports)
        .await
        .expect("observe the sealed CLI");
    assert_eq!(observed.response["exit"], 0, "{}", observed.response);
    observed.side_effects
}

#[tokio::test]
#[cfg(unix)]
async fn live_cli_replay_captures_directory_presence_and_skips_symlinks() {
    let vectors = directory_vectors();
    let rows = vectors["effects"].as_array().expect("capture vectors");
    let effects = rows
        .iter()
        .map(|row| json!({"channel": "cli_files_write", "match": row["match"], "recorded": []}))
        .collect();
    let expected: Vec<_> = rows.iter().map(|row| row["recorded"].clone()).collect();
    assert_eq!(
        observe_directory_probe(&vectors, effects).await,
        expected,
        "live CLI captures must include directory presence and omit symlinks"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn live_cli_replay_preserves_existing_cli_file_effects() {
    let vectors = directory_vectors();
    let effects: Vec<_> = vectors["existing_cases"]
        .as_array()
        .expect("legacy cases")
        .iter()
        .flat_map(|name| {
            let (_, case) = v3_case(name.as_str().expect("case file name"));
            case.side_effects
                .into_iter()
                .filter(|effect| effect["channel"] == "cli_files_write")
        })
        .collect();
    assert!(
        !effects.is_empty(),
        "the existing cases record file effects"
    );
    let expected: Vec<_> = effects
        .iter()
        .map(|effect| effect["recorded"].clone())
        .collect();
    assert_eq!(observe_directory_probe(&vectors, effects).await, expected);
}

/// The archive fixture's spec from the shared fixture file.
fn archive_spec() -> Value {
    fixtures()["archive"].clone()
}

/// The lowercase hex sha256 of the file at `path`, or of no bytes when it cannot be read.
fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    format!("{:x}", Sha256::digest(&bytes))
}

#[test]
fn the_archive_fixture_is_a_fresh_directory_under_the_home_holding_the_pinned_archive() {
    let spec = archive_spec();
    let dir = spec["dir"]
        .as_str()
        .expect("the archive fixture names its directory");
    let file = spec["file"]
        .as_str()
        .expect("the archive fixture names its file");
    let variants = spec["variants"]
        .as_object()
        .expect("the archive fixture lists its variants");
    assert!(!variants.is_empty(), "the archive fixture lists no variant");
    let sandbox = tempfile::tempdir().expect("sandbox");
    let home = sandbox.path().canonicalize().expect("canonical home");
    for (variant, pins) in variants {
        let pinned = pins["sha256"]
            .as_str()
            .expect("each archive variant pins its sha256");
        let built = archive_fixture(&home, "cli_probe_archive_cwd", variant)
            .expect("the archive fixture builds");
        assert_eq!(
            built,
            home.join(dir).join("cli_probe_archive_cwd"),
            "the archive fixture is not the case's directory under the home"
        );
        assert_eq!(
            sha256_hex(&built.join(file)),
            pinned,
            "the {variant} archive is not the pinned archive"
        );
        std::fs::write(built.join("left-over.txt"), "an earlier run's write\n").expect("left over");
        let again = archive_fixture(&home, "cli_probe_archive_cwd", variant)
            .expect("the archive fixture rebuilds");
        assert!(
            !again.join("left-over.txt").exists(),
            "a rebuilt archive fixture kept an earlier run's file"
        );
        assert_eq!(sha256_hex(&again.join(file)), pinned);
    }
}

#[test]
fn the_policy_admits_each_archive_variant_the_fixture_file_lists_with_the_archive_cwd() {
    let spec = archive_spec();
    let variants = spec["variants"]
        .as_object()
        .expect("the archive fixture lists its variants");
    for variant in variants.keys() {
        assert_eq!(
            archive_refusal(json!("archive"), json!(variant)),
            None,
            "the policy refuses the archive variant {variant}"
        );
    }
}

#[test]
fn an_archive_variant_outside_the_fixture_file_or_the_archive_cwd_is_refused() {
    let values = [
        (json!("archive"), json!("zip")),
        (json!("archive"), json!(["with_manifest"])),
        (json!("archive"), Value::Null),
        (json!("git"), json!("with_manifest")),
        (json!("scratch"), json!("without_manifest")),
    ];
    for (cwd, archive) in values {
        let refused = archive_refusal(cwd.clone(), archive.clone()).unwrap_or_default();
        assert!(
            refused.contains("archive variant"),
            "an archive variant of {archive} with the cwd {cwd} is not refused as an archive \
             variant: {refused:?}"
        );
    }
}

#[test]
fn an_archive_cwd_naming_no_listed_variant_is_refused_before_it_is_built() {
    let dir = tempfile::tempdir().expect("sandbox");
    let (home, scratch) = (dir.path().join("home"), dir.path().join("cwd"));
    for directory in [&home, &scratch] {
        std::fs::create_dir_all(directory).expect("sandbox dir");
    }
    let archive_dir = archive_spec()["dir"]
        .as_str()
        .expect("the archive fixture names its directory")
        .to_owned();
    for variant in [json!("zip"), json!(["with_manifest"]), Value::Null] {
        let (mut value, _) = v3_case("cli_schema_help.json");
        value["invocation"]["cwd"] = json!("archive");
        value["invocation"][ARCHIVE_KEY] = variant.clone();
        let case = parse_case(&value).expect("the archive cwd case loads");
        let refused = case_cwd(&case, &home, &scratch).err().unwrap_or_default();
        assert!(
            refused.contains("archive variant"),
            "an archive cwd naming the variant {variant} is not refused as an archive variant: \
             {refused:?}"
        );
        let built = home.join(&archive_dir).join(&case.name);
        assert!(
            !built.exists(),
            "a refused archive variant {variant} still built {}",
            built.display()
        );
    }
}

#[test]
fn an_archive_cwd_is_refused_when_the_sealed_home_holds_a_daemon_pid_file() {
    // unpack stops the daemon <GOBBY_HOME>/gobby.pid names and, once done, starts a detached
    // daemon process, so the archive cwd runs only in a home with no pid file.
    let sandbox = tempfile::tempdir().expect("sandbox");
    let home = sandbox.path().canonicalize().expect("canonical home");
    std::fs::write(home.join("gobby.pid"), format!("{}\n", std::process::id())).expect("pid");
    let refused = archive_fixture(&home, "cli_probe_archive_pid", "with_manifest")
        .err()
        .unwrap_or_default();
    assert!(
        refused.contains("gobby.pid"),
        "an archive fixture is built in a home holding a daemon pid file: {refused:?}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn the_sealed_cli_child_runs_under_test_protection_marked_with_its_sealed_home() {
    // Under test protection with the isolated-home marker naming the sealed home, the CLI's
    // daemon stop reads pid files only under that home and signals a pid only while it holds
    // that home's daemon lock, as the Python sandbox's child env does.
    let (value, _) = v3_case("cli_schema_help.json");
    let case = parse_case(&value).expect("the cli case loads");
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(
        dir.path(),
        "gobby-env-probe",
        concat!(
            "printf 'protect=%s\\n' \"${GOBBY_TEST_PROTECT:-unset}\"\n",
            "printf 'marker=%s\\n' \"${GOBBY_E2E_ISOLATED_HOME:-unset}\"\n",
        ),
    ));
    let home = tempfile::tempdir().expect("home");
    let outcome = observe(&case, home.path(), &open_window(), &transports).await;
    assert!(
        outcome.is_ok(),
        "the env probe is not observed: {:?}",
        outcome.as_ref().err().map(ToString::to_string)
    );
    let observed = outcome.expect("checked above");
    assert_eq!(
        observed.response["stdout"],
        json!("protect=1\nmarker=@root:home@\n"),
        "the sealed CLI child does not run under test protection marked with its sealed home"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn an_archive_cwd_case_runs_beside_its_archive_and_aliases_the_archive_path() {
    let case = case_with_cwd(json!("archive"));
    let file = archive_spec()["file"]
        .as_str()
        .expect("the archive fixture names its file")
        .to_owned();
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(
        dir.path(),
        "gobby-archive-probe",
        &format!(
            concat!(
                "printf 'archive=%s\\n' \"$PWD/{file}\"\n",
                "if [ -f '{file}' ]; then printf 'exists=yes\\n'; ",
                "else printf 'exists=no\\n'; fi\n",
                "case \"$PWD\" in \"$HOME\"/*) printf 'under=home\\n' ;; ",
                "*) printf 'under=elsewhere\\n' ;; esac\n",
            ),
            file = file
        ),
    ));
    let home = tempfile::tempdir().expect("home");
    let outcome = observe(&case, home.path(), &open_window(), &transports).await;
    assert!(
        outcome.is_ok(),
        "an archive cwd case is not observed: {:?}",
        outcome.as_ref().err().map(ToString::to_string)
    );
    let observed = outcome.expect("checked above");
    assert_eq!(
        observed.response["stdout"],
        json!("archive=@root:archive@\nexists=yes\nunder=home\n"),
        "the child does not run beside its archive, or the archive path is not aliased"
    );
}

/// The plan fixture's spec from the shared fixture file.
fn plan_spec() -> Value {
    fixtures()["plan"].clone()
}

/// The text of the file at `path`, or "" when it cannot be read.
fn file_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// The policy's refusal of a `status` case whose invocation names `cwd` and the plan file
/// variant `plan`, or `None`.
fn plan_refusal(cwd: Value, plan: Value) -> Option<String> {
    let mut invocation = json!({"argv": ["status"], "stdin": null, "cwd": cwd});
    invocation[PLAN_KEY] = plan;
    invocation_refusal(invocation)
}

#[test]
fn the_plan_fixture_is_a_fresh_project_directory_under_the_home_holding_each_variants_plan() {
    let spec = plan_spec();
    let dir = spec["dir"]
        .as_str()
        .expect("the plan fixture names its directory");
    let file = spec["file"]
        .as_str()
        .expect("the plan fixture names its plan file");
    let files = spec["files"]
        .as_object()
        .expect("the plan fixture lists its files");
    let variants = spec["variants"]
        .as_object()
        .expect("the plan fixture lists its variants");
    assert!(!variants.is_empty(), "the plan fixture lists no variant");
    let sandbox = tempfile::tempdir().expect("sandbox");
    let home = sandbox.path().canonicalize().expect("canonical home");
    for (variant, pins) in variants {
        let text = pins["text"]
            .as_str()
            .expect("each plan variant gives its text");
        let built =
            plan_fixture(&home, "cli_probe_plan_cwd", variant).expect("the plan fixture builds");
        assert_eq!(
            built,
            home.join(dir).join("cli_probe_plan_cwd"),
            "the plan fixture is not the case's directory under the home"
        );
        for (name, expected) in files {
            assert_eq!(
                Value::String(file_text(&built.join(name))),
                *expected,
                "the {variant} plan fixture does not hold the fixture file {name}"
            );
        }
        assert_eq!(
            file_text(&built.join(file)),
            text,
            "the plan fixture does not hold the {variant} plan file"
        );
        std::fs::write(built.join("left-over.txt"), "an earlier run's write\n").expect("left over");
        let again =
            plan_fixture(&home, "cli_probe_plan_cwd", variant).expect("the plan fixture rebuilds");
        assert!(
            !again.join("left-over.txt").exists(),
            "a rebuilt plan fixture kept an earlier run's file"
        );
        assert_eq!(file_text(&again.join(file)), text);
    }
}

#[test]
fn a_plan_fixture_naming_no_listed_variant_is_refused_before_it_is_built() {
    let sandbox = tempfile::tempdir().expect("sandbox");
    let home = sandbox.path().canonicalize().expect("canonical home");
    let refused = plan_fixture(&home, "cli_probe_plan_variant", "draft")
        .err()
        .unwrap_or_default();
    assert!(
        refused.contains("plan variant"),
        "a plan fixture of an unlisted variant is not refused as a plan variant: {refused:?}"
    );
    let dir = plan_spec()["dir"]
        .as_str()
        .expect("the plan fixture names its directory")
        .to_owned();
    let built = home.join(dir).join("cli_probe_plan_variant");
    assert!(
        !built.exists(),
        "a refused plan variant still built {}",
        built.display()
    );
}

#[test]
fn a_plan_cwd_naming_a_variant_that_is_not_a_name_is_refused() {
    let dir = tempfile::tempdir().expect("sandbox");
    let (home, scratch) = (dir.path().join("home"), dir.path().join("cwd"));
    for directory in [&home, &scratch] {
        std::fs::create_dir_all(directory).expect("sandbox dir");
    }
    for variant in [json!(["valid"]), Value::Null] {
        let (mut value, _) = v3_case("cli_schema_help.json");
        value["invocation"]["cwd"] = json!("plan");
        value["invocation"][PLAN_KEY] = variant.clone();
        let case = parse_case(&value).expect("the plan cwd case loads");
        let refused = case_cwd(&case, &home, &scratch).err().unwrap_or_default();
        assert!(
            refused.contains("plan variant"),
            "a plan cwd naming the variant {variant} is not refused as a plan variant: \
             {refused:?}"
        );
    }
}

#[test]
fn the_policy_admits_each_plan_variant_the_fixture_file_lists_with_the_plan_cwd() {
    let spec = plan_spec();
    let variants = spec["variants"]
        .as_object()
        .expect("the plan fixture lists its variants");
    for variant in variants.keys() {
        assert_eq!(
            plan_refusal(json!("plan"), json!(variant)),
            None,
            "the policy refuses the plan variant {variant}"
        );
    }
}

#[test]
fn a_plan_variant_outside_the_fixture_file_or_the_plan_cwd_is_refused() {
    let values = [
        (json!("plan"), json!("draft")),
        (json!("plan"), json!(["valid"])),
        (json!("plan"), Value::Null),
        (json!("archive"), json!("valid")),
        (json!("scratch"), json!("no_deliverable")),
    ];
    for (cwd, plan) in values {
        let refused = plan_refusal(cwd.clone(), plan.clone()).unwrap_or_default();
        assert!(
            refused.contains("plan variant"),
            "a plan variant of {plan} with the cwd {cwd} is not refused as a plan variant: \
             {refused:?}"
        );
    }
}

#[tokio::test]
#[cfg(unix)]
async fn a_plan_cwd_case_runs_beside_its_plan_file_in_its_own_project() {
    let case = case_with_cwd(json!("plan"));
    let file = plan_spec()["file"]
        .as_str()
        .expect("the plan fixture names its plan file")
        .to_owned();
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(
        dir.path(),
        "gobby-plan-probe",
        &format!(
            concat!(
                "printf 'plan=%s\\n' \"$PWD/{file}\"\n",
                "if [ -f '{file}' ]; then printf 'exists=yes\\n'; ",
                "else printf 'exists=no\\n'; fi\n",
                "if [ -f .gobby/project.json ]; then printf 'project=yes\\n'; ",
                "else printf 'project=no\\n'; fi\n",
                "case \"$PWD\" in \"$HOME\"/*) printf 'under=home\\n' ;; ",
                "*) printf 'under=elsewhere\\n' ;; esac\n",
            ),
            file = file
        ),
    ));
    let home = tempfile::tempdir().expect("home");
    let outcome = observe(&case, home.path(), &open_window(), &transports).await;
    assert!(
        outcome.is_ok(),
        "a plan cwd case is not observed: {:?}",
        outcome.as_ref().err().map(ToString::to_string)
    );
    let observed = outcome.expect("checked above");
    assert_eq!(
        observed.response["stdout"],
        json!(format!(
            "plan=@root:cwd@/{file}\nexists=yes\nproject=yes\nunder=home\n"
        )),
        "the child does not run beside its plan file in its own project"
    );
}
