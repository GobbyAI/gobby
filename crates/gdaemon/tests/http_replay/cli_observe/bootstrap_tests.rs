//! The sealed CLI bootstrap's keys, pinned by the shared `tests/contracts/cli_sealed_bootstrap.json`,
//! which the Python sandbox's bootstrap names too (`tests/contracts/test_cli_sealed_bootstrap.py`).
//!
//! `gobby pack --dry-run` lists the files home and the PostgreSQL backup rows only when the
//! bootstrap names `files_home` and `database_url`, so a sealed bootstrap that names fewer keys
//! than the Python sandbox's prints a different listing.
//!
//! The probe is a POSIX `sh` script that uses only shell builtins, so it runs whatever `PATH`
//! the observer gives it. It never prints the run database URL, only whether the bootstrap names
//! the one the run was given.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::super::corpus::{Case, parse_case};
use super::super::{contracts_dir, read_value, v3_case};

/// A loopback daemon URL away from the operator's ports. The probe never dials it.
const TARGET_URL: &str = "http://127.0.0.1:39119";

/// A per-run harness database on the isolated test hub. The probe never dials it.
const RUN_DATABASE_URL: &str =
    "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_harness_4242_0123456789ab";

/// The shared sealed bootstrap: each key and the aliased value the bootstrap must give it.
fn sealed_bootstrap() -> Vec<(String, String)> {
    let file = read_value(&contracts_dir().join("cli_sealed_bootstrap.json"));
    let Some(entries) = file.as_object() else {
        panic!("the shared sealed bootstrap file is not a JSON object");
    };
    let mut keys: Vec<(String, String)> = entries
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_owned()))
        .collect();
    keys.sort();
    keys
}

fn schema_help() -> Case {
    let (value, _) = v3_case("cli_schema_help.json");
    parse_case(&value).expect("the cli case loads")
}

/// Writes an executable `gobby` stand-in under `dir` with `body` as its script.
fn probe(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("gobby-bootstrap-probe");
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// Prints each bootstrap line as `key=value`, unquoted, with the database URL replaced by
/// `@run:database_url@` when it is the run's and by `other` when it is not, then whether the
/// files home directory exists.
fn bootstrap_probe_body() -> String {
    format!(
        "while IFS= read -r line; do\n\
         key=${{line%%:*}}\n\
         value=${{line#*: }}\n\
         value=${{value#\\\"}}; value=${{value%\\\"}}\n\
         value=${{value#\\'}}; value=${{value%\\'}}\n\
         if [ \"$key\" = database_url ]; then\n\
         if [ \"$value\" = \"{RUN_DATABASE_URL}\" ]; then value=@run:database_url@; else value=other; fi\n\
         fi\n\
         printf '%s=%s\\n' \"$key\" \"$value\"\n\
         done < \"$GOBBY_HOME/bootstrap.yaml\"\n\
         if [ -d \"$GOBBY_HOME/files\" ]; then printf 'files_home_dir=yes\\n'; fi\n\
         exit 0\n"
    )
}

#[test]
fn the_sealed_cli_bootstrap_names_the_shared_sealed_bootstrap_keys() {
    let expected = sealed_bootstrap();
    assert!(
        expected.iter().any(|(key, _)| key == "files_home")
            && expected.iter().any(|(key, _)| key == "database_url"),
        "the shared sealed bootstrap does not name the files home and the run database"
    );
    let dir = tempfile::tempdir().expect("probe directory");
    let binary = probe(dir.path(), &bootstrap_probe_body());
    let result = super::run_sealed_with_database(
        &schema_help(),
        &binary,
        TARGET_URL,
        Some(RUN_DATABASE_URL),
    );
    assert!(
        result.is_ok(),
        "the bootstrap probe is not run: {:?}",
        result.as_ref().err().map(ToString::to_string)
    );
    let response = result.expect("checked above").response;
    assert_eq!(response["exit"], 0, "{response}");
    let stdout = response["stdout"].as_str().unwrap_or_default();
    let named: Vec<(String, String)> = stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let missing: Vec<&(String, String)> = expected
        .iter()
        .filter(|entry| !named.contains(entry))
        .collect();
    assert!(
        missing.is_empty(),
        "the sealed CLI bootstrap does not name the shared keys {missing:?}; it names {named:?}"
    );
    assert!(
        named.contains(&("files_home_dir".to_owned(), "yes".to_owned())),
        "the sealed files home is not a directory: {named:?}"
    );
}

#[test]
fn a_sealed_cli_run_with_no_run_database_is_refused_before_the_cli_runs() {
    let dir = tempfile::tempdir().expect("probe directory");
    let marker = dir.path().join("ran");
    let binary = probe(
        dir.path(),
        &format!(": > \"{}\"\nexit 0\n", marker.display()),
    );
    let result = super::run_sealed_with_database(&schema_help(), &binary, TARGET_URL, None);
    let ran = marker.exists();
    assert!(
        result.is_err(),
        "a sealed run with no run database was not refused (the CLI ran: {ran})"
    );
    let detail = result
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(detail.contains("run database"), "{detail}");
    assert!(!ran, "the CLI ran before the refusal");
}
