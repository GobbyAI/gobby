//! The sealed CLI observer spawns only what the CLI send policy admits.
//!
//! A case the policy refuses starts no child, and a case it admits runs with its run placeholders
//! expanded, the argv the Python recorder ran. Each probe is a POSIX `sh` script that uses only
//! shell builtins, so it runs whatever `PATH` the observer gives it.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::super::corpus::{Case, parse_case};
use super::super::{PROBE_RUN_DATABASE_URL, Transports, observe, open_window, v3_case};

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
const TARGET_URL: &str = "http://127.0.0.1:39118";

/// Writes an executable `gobby` stand-in named `name` under `dir` with `body` as its script.
fn probe(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// The recorded `schema --help` cli case with `argv` in place of its own.
fn case_with_argv(argv: Value) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["invocation"]["argv"] = argv;
    parse_case(&value).expect("the cli case with a replaced argv loads")
}

fn transports_for(gobby: PathBuf) -> Transports {
    let mut transports = Transports::recorded();
    transports.gobby = gobby;
    transports.cli_daemon_url = Some(TARGET_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    transports
}

#[tokio::test]
async fn a_cli_case_the_policy_refuses_starts_no_child() {
    let case = case_with_argv(json!(["schema", "--help", "/etc/hosts"]));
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
        "the observer spawned a cli case whose argv names a path outside the run home"
    );
    let error = outcome.expect_err("a refused cli case is an error, not an observation");
    let message = error.to_string();
    assert!(
        message.contains(&case.name) && message.contains("/etc/hosts"),
        "the refusal names neither the case nor the refused path: {message}"
    );
}

#[tokio::test]
async fn an_admitted_cli_case_runs_its_argv_with_the_run_placeholders_expanded() {
    let case = case_with_argv(json!(["schema", "--help", "@root:cwd@"]));
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(
        dir.path(),
        "gobby-argv-probe",
        concat!(
            "if [ \"$3\" = \"$PWD\" ]; then printf 'third=cwd\\n'; ",
            "else printf 'third=raw:%s\\n' \"$3\"; fi\n",
        ),
    ));
    let home = tempfile::tempdir().expect("home");
    let observed = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect("an admitted cli case is observed");

    assert_eq!(
        observed.response["stdout"],
        json!("third=cwd\n"),
        "the child does not get the case's argv with @root:cwd@ expanded to its own cwd"
    );
}

/// A replay target that names no run database: the observer's roots name none, so a case naming
/// `@run:database_url@` is refused by the policy in every mode before a child starts, never run
/// with an empty argument in its place.
#[tokio::test]
async fn a_run_database_placeholder_is_refused_when_the_replay_has_no_run_database() {
    for mode in ["live", "test_hub"] {
        let mut case = case_with_argv(json!(["schema", "--help", "@run:database_url@"]));
        let mut invocation = case.invocation.take().expect("a cli invocation");
        invocation["sandbox"] = json!(mode);
        case.invocation = Some(invocation);
        let dir = tempfile::tempdir().expect("probe dir");
        let marker = dir.path().join("ran");
        let mut transports = transports_for(probe(
            dir.path(),
            "gobby-marker-probe",
            &format!(": > '{}'\n", marker.display()),
        ));
        transports.cli_database_url = None;
        let home = tempfile::tempdir().expect("home");
        let outcome = observe(&case, home.path(), &open_window(), &transports).await;

        assert!(
            !marker.exists(),
            "in mode {mode} the observer spawned a case naming the run database it does not have"
        );
        let message = outcome
            .expect_err("a case naming a missing run database is refused")
            .to_string();
        assert!(
            message.contains(&case.name)
                && message.contains("@run:database_url@")
                && message.contains("no database URL"),
            "in mode {mode} the refusal does not name the case and the missing run database: \
             {message}"
        );
    }
}
