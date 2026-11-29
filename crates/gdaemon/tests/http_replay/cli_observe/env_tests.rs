//! The sealed CLI child's home-bound environment, pinned by the shared
//! `tests/contracts/cli_child_env.json`, which the Python sandbox's child carries too
//! (`tests/contracts/test_cli_isolated_home_marker.py`).
//!
//! The probe is a POSIX `sh` script that uses only shell builtins, so it runs whatever `PATH`
//! the observer gives it.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::super::corpus::parse_case;
use super::super::{
    PROBE_RUN_DATABASE_URL, Transports, contracts_dir, observe, open_window, read_value, v3_case,
};

/// A loopback daemon URL away from the operator's ports. The probe never dials it.
const TARGET_URL: &str = "http://127.0.0.1:39119";

/// The shared child env: each variable name and the aliased value the child must see.
fn child_env() -> Vec<(String, String)> {
    let file = read_value(&contracts_dir().join("cli_child_env.json"));
    let Some(entries) = file.as_object() else {
        panic!("the shared child env file is not a JSON object");
    };
    let mut env: Vec<(String, String)> = entries
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_owned()))
        .collect();
    env.sort();
    env
}

/// Writes an executable `gobby` stand-in under `dir` that prints each of `names` as `name=value`.
fn env_probe(dir: &Path, names: &[&str]) -> PathBuf {
    let body: String = names
        .iter()
        .map(|name| format!("printf '{name}=%s\\n' \"${{{name}:-unset}}\"\n"))
        .collect();
    let path = dir.join("gobby-child-env-probe");
    std::fs::write(&path, format!("#!/bin/sh\n{body}exit 0\n")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

#[tokio::test]
async fn the_sealed_cli_child_env_is_the_shared_child_env() {
    let expected = child_env();
    assert!(
        expected
            .iter()
            .any(|(name, value)| name == "GOBBY_E2E_ISOLATED_HOME" && value == "@root:home@"),
        "the shared child env does not bind the isolated-home marker to the sealed home"
    );
    let names: Vec<&str> = expected.iter().map(|(name, _)| name.as_str()).collect();
    let dir = tempfile::tempdir().expect("probe dir");
    let mut transports = Transports::recorded();
    transports.gobby = env_probe(dir.path(), &names);
    transports.cli_daemon_url = Some(TARGET_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let (value, _) = v3_case("cli_schema_help.json");
    let case = parse_case(&value).expect("the cli case loads");
    let home = tempfile::tempdir().expect("home");
    let outcome = observe(&case, home.path(), &open_window(), &transports).await;
    assert!(
        outcome.is_ok(),
        "the env probe is not observed: {:?}",
        outcome.as_ref().err().map(ToString::to_string)
    );
    let observed = outcome.expect("checked above");
    let want: String = expected
        .iter()
        .map(|(name, value)| format!("{name}={value}\n"))
        .collect();
    assert_eq!(
        observed.response["stdout"],
        json!(want),
        "the sealed CLI child's home-bound env is not the shared child env"
    );
    assert_eq!(observed.response["exit"], Value::from(0));
}
