//! The sealed CLI replay: a CLI case never dials the default daemon port.
//!
//! A CLI case runs its entry point only against the daemon its replay names. That run gets its own
//! temporary home holding a `bootstrap.yaml` bound to that daemon, and `GOBBY_DAEMON_URL` set to
//! it, so a bootstrap reader that ignores the variable still never reaches 127.0.0.1:60887. A
//! self-replay names no daemon: it answers the case from its recording, response, `db_delta` and
//! side effects alike, the way the HTTP stub target answers the recording, and runs nothing.
//!
//! Each probe below is a POSIX `sh` script that uses only shell builtins, so it reports its
//! environment whatever `PATH` the observer gives it.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use serde_json::json;
use serde_json::{Map, Value};

use super::corpus::parse_case;
use super::corpus_pilot::V3_KEY_ORDER;
use super::{
    DriverError, PROBE_RUN_DATABASE_URL, Replay, Transports, classify, no_waivers, observe,
    open_window, v3_case,
};

/// The operator daemon's default port, which no replay may dial or name.
#[cfg(unix)]
const DEFAULT_DAEMON_PORT: &str = "60887";

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
const TARGET_PORT: u16 = 39_117;

fn target_url() -> String {
    format!("http://127.0.0.1:{TARGET_PORT}")
}

/// Writes an executable `gobby` stand-in named `name` under `dir` with `body` as its script.
#[cfg(unix)]
fn probe(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// A probe that prints its daemon URL, its homes and its home's `bootstrap.yaml`, one line each.
#[cfg(unix)]
fn environment_probe(dir: &Path) -> PathBuf {
    probe(
        dir,
        "gobby-environment-probe",
        concat!(
            "printf 'url=%s\\n' \"$GOBBY_DAEMON_URL\"\n",
            "printf 'home=%s\\n' \"$HOME\"\n",
            "printf 'gobby_home=%s\\n' \"$GOBBY_HOME\"\n",
            "if [ -f \"$GOBBY_HOME/bootstrap.yaml\" ]; then\n",
            "  while IFS= read -r line; do printf 'bootstrap:%s\\n' \"$line\"; done",
            " < \"$GOBBY_HOME/bootstrap.yaml\"\n",
            "else\n",
            "  printf 'no-bootstrap\\n'\n",
            "fi\n",
        ),
    )
}

/// The value of the first `prefix` line of `stdout`, if any.
#[cfg(unix)]
fn reported<'a>(stdout: &'a str, prefix: &str) -> Option<&'a str> {
    stdout.lines().find_map(|line| line.strip_prefix(prefix))
}

#[tokio::test]
#[cfg(unix)]
async fn a_cli_case_runs_in_a_sealed_home_bound_to_its_daemon_url() {
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let mut transports = Transports::recorded();
    transports.gobby = environment_probe(dir.path());
    transports.cli_daemon_url = Some(target_url());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let shared = tempfile::tempdir().expect("shared home");
    let observed = observe(&case, shared.path(), &open_window(), &transports)
        .await
        .expect("observe");
    let stdout = observed.response["stdout"]
        .as_str()
        .expect("the probe's stdout is text")
        .to_owned();

    // The observer aliases the run's roots and the daemon's port in CLI output, so the URL names
    // exactly the replay's daemon port and the homes are exactly the sealed run's own home.
    assert_eq!(
        reported(&stdout, "url="),
        Some("http://127.0.0.1:@port:daemon@"),
        "the CLI does not get the replay's daemon URL as GOBBY_DAEMON_URL:\n{stdout}"
    );
    let bootstrap: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("bootstrap:"))
        .collect();
    assert!(
        !bootstrap.is_empty(),
        "the CLI runs with no bootstrap.yaml in its GOBBY_HOME:\n{stdout}"
    );
    assert!(
        bootstrap.contains(&"bind_host: 127.0.0.1")
            && bootstrap.contains(&"daemon_port: @port:daemon@"),
        "the sealed bootstrap.yaml is not bound to the replay's daemon:\n{stdout}"
    );
    assert!(
        !stdout.contains(DEFAULT_DAEMON_PORT),
        "the CLI's environment names the default daemon port:\n{stdout}"
    );
    assert_eq!(
        reported(&stdout, "home="),
        Some("@root:home@"),
        "the CLI does not run in the sealed home of its own run:\n{stdout}"
    );
    assert_eq!(
        reported(&stdout, "gobby_home="),
        Some("@root:home@"),
        "HOME and GOBBY_HOME differ:\n{stdout}"
    );
    assert!(
        !stdout.contains(&shared.path().display().to_string()),
        "the CLI runs in the shared home:\n{stdout}"
    );
}

/// The recorded cli case with a recorded `db_delta` entry and side effect grafted on, in the
/// loader's key order: a self-replay must answer all three from the recording.
fn cli_case_with_recorded_effects() -> Value {
    let (mut value, _) = v3_case("cli_schema_help.json");
    let (effects, _) = v3_case("config_values_patch.json");
    value["db_delta"] = effects["db_delta"].clone();
    value["side_effects"] = effects["side_effects"].clone();
    let ordered: Map<String, Value> = V3_KEY_ORDER
        .iter()
        .filter_map(|key| {
            value
                .get(*key)
                .map(|item| ((*key).to_owned(), item.clone()))
        })
        .collect();
    Value::Object(ordered)
}

#[tokio::test]
async fn a_self_replayed_cli_case_is_answered_from_its_recording_without_running_the_cli() {
    let value = cli_case_with_recorded_effects();
    let case = parse_case(&value).expect("the grafted cli case loads");
    let dir = tempfile::tempdir().expect("probe dir");
    let marker = dir.path().join("ran");
    let mut transports = Transports::recorded();
    #[cfg(unix)]
    {
        transports.gobby = probe(
            dir.path(),
            "gobby-marker-probe",
            &format!(": > '{}'\nprintf 'probe output\\n'\n", marker.display()),
        );
    }
    #[cfg(not(unix))]
    {
        transports.gobby = dir.path().join("absent-probe.exe");
    }
    assert_eq!(
        transports.cli_daemon_url, None,
        "a self-replay names no daemon"
    );
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &transports)
        .await
        .expect("observe");

    assert!(
        !marker.exists(),
        "a self-replay with no daemon URL ran the CLI entry point"
    );
    assert_eq!(
        observed.response, value["response"],
        "a self-replayed cli case is not answered from its recording"
    );
    let replay = classify(&case, &no_waivers(), &observed, &window);
    assert!(
        matches!(replay, Ok(Replay::Match)),
        "a self-replayed cli case with a recorded db_delta and side effect does not match: \
         {replay:?}"
    );
}

#[tokio::test]
async fn a_missing_cli_entry_point_is_a_typed_error_naming_its_path_and_uv_sync() {
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let absent = dir.path().join(".venv/bin/gobby");
    let mut transports = Transports::recorded();
    transports.gobby = absent.clone();
    transports.cli_daemon_url = Some(target_url());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("a missing entry point is refused");

    #[cfg(unix)]
    {
        assert!(
            matches!(
                &error,
                DriverError::MissingCli { case: name, path } if *name == case.name && *path == absent
            ),
            "a missing entry point is not the typed MissingCli error: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains(&case.name)
                && message.contains(&absent.display().to_string())
                && message.contains("uv sync --frozen"),
            "the error names neither the missing path nor `uv sync --frozen`: {message}"
        );
    }
    #[cfg(not(unix))]
    {
        assert!(matches!(error, DriverError::UnsupportedSealedCli));
        assert_eq!(error.to_string(), "sealed live CLI replay requires Unix");
        assert_eq!(format!("{error:?}"), "UnsupportedSealedCli");
    }
}

#[test]
#[cfg(unix)]
fn a_service_start_reset_requires_a_boolean() {
    let (_, mut case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let binary = probe(dir.path(), "gobby-service-probe", "exit 0\n");
    for reset in [json!("true"), json!(1), json!(null)] {
        case.invocation.as_mut().expect("CLI invocation")["reset_service_start"] = reset;
        let result = super::cli_observe::run_sealed_with_database(
            &case,
            &binary,
            &target_url(),
            Some(PROBE_RUN_DATABASE_URL),
        );
        assert!(
            matches!(&result, Err(DriverError::Shape(detail)) if detail.contains("reset_service_start must be a boolean")),
            "the non-boolean reset was not refused as such: {result:?}"
        );
    }
}

#[test]
#[cfg(unix)]
fn a_boolean_service_start_reset_is_admitted() {
    let (_, mut case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let binary = probe(dir.path(), "gobby-service-probe", "exit 0\n");
    for reset in [true, false] {
        case.invocation.as_mut().expect("CLI invocation")["reset_service_start"] = json!(reset);
        let result = super::cli_observe::run_sealed_with_database(
            &case,
            &binary,
            &target_url(),
            Some(PROBE_RUN_DATABASE_URL),
        );
        assert!(result.is_ok(), "the boolean reset was refused: {result:?}");
    }
}

#[tokio::test]
#[cfg(unix)]
async fn a_cli_daemon_url_on_the_default_port_is_refused_before_the_cli_runs() {
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let marker = dir.path().join("ran");
    let mut transports = Transports::recorded();
    transports.gobby = probe(
        dir.path(),
        "gobby-marker-probe",
        &format!(": > '{}'\n", marker.display()),
    );
    transports.cli_daemon_url = Some(format!("http://127.0.0.1:{DEFAULT_DAEMON_PORT}"));
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("the default port is refused");

    assert!(
        matches!(&error, DriverError::Shape(detail) if detail.contains("default port")),
        "a daemon URL on the default port is not refused as such: {error:?}"
    );
    assert!(
        !marker.exists(),
        "the CLI ran against the default daemon port"
    );
}

/// The error a live replay against `daemon_url` and `database_url` stops with, and whether the
/// CLI ran before it stopped.
#[cfg(unix)]
async fn refused_run(daemon_url: &str, database_url: &str) -> (DriverError, bool) {
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let marker = dir.path().join("ran");
    let mut transports = Transports::recorded();
    transports.gobby = probe(
        dir.path(),
        "gobby-marker-probe",
        &format!(": > '{}'\n", marker.display()),
    );
    transports.cli_daemon_url = Some(daemon_url.to_owned());
    transports.cli_database_url = Some(database_url.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("the run is refused");
    (error, marker.exists())
}

#[tokio::test]
#[cfg(unix)]
async fn a_cli_daemon_url_off_loopback_is_refused_before_the_cli_runs() {
    for host in ["example.com", "10.0.0.5", "0.0.0.0"] {
        let url = format!("http://{host}:{TARGET_PORT}");
        let (error, ran) = refused_run(&url, PROBE_RUN_DATABASE_URL).await;
        assert!(
            matches!(&error, DriverError::Shape(detail) if detail.contains("loopback")),
            "the daemon URL {url} is not refused as off loopback: {error:?}"
        );
        assert!(!ran, "the CLI ran against the daemon URL {url}");
    }
}

#[tokio::test]
#[cfg(unix)]
async fn a_run_database_that_is_not_a_harness_database_on_the_test_hub_is_refused_first() {
    let refused = [
        "postgresql://gobby_test:gobby_test@10.0.0.5:60892/gobby_harness_4242_0123456789ab",
        "postgresql://gobby_test:gobby_test@127.0.0.1:60891/gobby_harness_4242_0123456789ab",
        "postgresql://gobby:gobby@127.0.0.1:60892/gobby_harness_4242_0123456789ab",
        "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby",
        "host=127.0.0.1 port=60892 user=gobby_test dbname=gobby_harness_4242_0123456789ab",
    ];
    for database_url in refused {
        let (error, ran) = refused_run(&target_url(), database_url).await;
        assert!(
            matches!(&error, DriverError::Shape(detail) if detail.contains("run database")),
            "the run database {database_url} is not refused: {error:?}"
        );
        assert!(!ran, "the CLI ran against the run database {database_url}");
    }
}
