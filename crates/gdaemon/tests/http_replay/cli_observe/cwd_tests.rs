//! The sealed CLI observer runs a case in the cwd fixture it names, as the Python recorder does
//! (`tests/contracts/test_recorder_v3_cli_fixtures.py` and `test_cli_send_policy.py`).
//!
//! The fixture names and the `git` fixture's commit come from the shared
//! `tests/contracts/cli_cwd_fixtures.json`. Each probe is a POSIX `sh` script that uses only
//! shell builtins, so it runs whatever `PATH` the observer gives it.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use super::super::cli_send_policy::{POLICY_PATH, SendRoots, check_cli_send, load_cli_policy};
use super::super::corpus::{Case, parse_case};
use super::super::{Transports, observe, open_window, v3_case};
use super::cwd::{CWD_FIXTURES_PATH, git_fixture};

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
const TARGET_URL: &str = "http://127.0.0.1:39119";

fn fixtures() -> Value {
    let text = std::fs::read_to_string(CWD_FIXTURES_PATH).expect("read the cwd fixture file");
    serde_json::from_str(&text).expect("the cwd fixture file is JSON")
}

/// Writes an executable `gobby` stand-in named `name` under `dir` with `body` as its script.
fn probe(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

fn transports_for(gobby: PathBuf) -> Transports {
    let mut transports = Transports::recorded();
    transports.gobby = gobby;
    transports.cli_daemon_url = Some(TARGET_URL.to_owned());
    transports
}

/// The recorded `schema --help` cli case with `cwd` as its invocation's cwd fixture.
fn case_with_cwd(cwd: Value) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["invocation"]["cwd"] = cwd;
    parse_case(&value).expect("the cli case with a cwd fixture loads")
}

/// The policy's refusal of a `status` case whose invocation names `cwd`, or `None`.
fn policy_refusal(cwd: Value) -> Option<String> {
    let dir = tempfile::tempdir().expect("sandbox");
    let (home, run_cwd) = (dir.path().join("home"), dir.path().join("cwd"));
    for directory in [&home, &run_cwd] {
        std::fs::create_dir(directory).expect("sandbox directory");
    }
    let policy = load_cli_policy(Path::new(POLICY_PATH)).expect("the shipped policy loads");
    let case = json!({
        "name": "cli_probe_case",
        "ledger_key": "CLI gobby status",
        "invocation": {"argv": ["status"], "stdin": null, "cwd": cwd},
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
