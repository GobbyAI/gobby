//! A CLI case run against a named daemon is compared on what its run did: the argv its stubbed
//! tools received and the rows its run database gained or lost. A `cli_files_write` capture root
//! must stay the canonical directory the run armed it on, though its captures are still the
//! recorded ones.
//!
//! The probe run databases live on the isolated test hub that `DATABASE_URL` names, accepted by
//! the shared hub guard; a test that needs one prints a skip line when `DATABASE_URL` is unset.
//!
//! The Python recorder captures each channel live (`tests/contracts/recorder_v3.py`,
//! `recorder_v3_cli.py` and `recorder_v3_cli_fixtures.py`). Its external argv is aliased as one
//! unit with the run's text and the account uid, then kept only for the tools the side effect
//! names. Each probe is a POSIX `sh` script; it calls only the stubbed tools on the sealed `PATH`
//! and absolute system paths.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};

use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{
    DbUrlError, GuardMode, check_test_hub, database_url_for_tests,
};
use serde_json::{Map, Value, json};

use super::super::corpus::{Case, parse_case};
use super::super::corpus_pilot::V3_KEY_ORDER;
use super::super::{DriverError, v3_case};
#[cfg(unix)]
use super::super::{
    PROBE_RUN_DATABASE_URL, Replay, Transports, classify, no_waivers, observe, open_window,
};

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
#[cfg(unix)]
const TARGET_URL: &str = "http://127.0.0.1:39121";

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

/// A `schema apply` cli case that exits 0 with no output, with `db_delta` and `side_effects`
/// grafted on as its recording.
fn quiet_case(db_delta: Value, side_effects: Value) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["name"] = json!("cli_live_check_probe");
    value["invocation"]["argv"] = json!(["schema", "apply"]);
    value["response"] = json!({"exit": 0, "stdout": "", "stderr": ""});
    value["db_delta"] = db_delta;
    value["side_effects"] = side_effects;
    let ordered: Map<String, Value> = V3_KEY_ORDER
        .iter()
        .filter_map(|key| {
            value
                .get(*key)
                .map(|item| ((*key).to_owned(), item.clone()))
        })
        .collect();
    parse_case(&Value::Object(ordered)).expect("the grafted cli case loads")
}

/// The replay of `case` run live through the probe `body`: its classification, or the driver
/// error that stopped the run.
#[cfg(unix)]
async fn replay(case: &Case, body: &str) -> Result<Replay, DriverError> {
    replay_on(case, body, PROBE_RUN_DATABASE_URL).await
}

/// [`replay`] with `database_url` as the replay target's run database.
#[cfg(unix)]
async fn replay_on(case: &Case, body: &str, database_url: &str) -> Result<Replay, DriverError> {
    let dir = tempfile::tempdir().expect("probe dir");
    let mut transports = transports_for(probe(dir.path(), "gobby-live-probe", body));
    transports.cli_database_url = Some(database_url.to_owned());
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(case, home.path(), &window, &transports).await?;
    classify(case, &no_waivers(), &observed, &window)
}

/// The case recording one `launchctl` call that names the account uid and the sealed home.
#[cfg(unix)]
fn launchctl_case() -> Case {
    quiet_case(
        json!([]),
        json!([{
            "channel": "external_argv",
            "match": {"tools": ["launchctl"]},
            "normalizers": {},
            "recorded": [{"tool": "launchctl", "argv": [
                "bootstrap",
                "gui/@account:uid@",
                "@root:home@/Library/LaunchAgents/probe.plist",
            ]}],
        }]),
    )
}

#[tokio::test]
#[cfg(unix)]
async fn a_live_cli_run_is_compared_on_the_external_argv_its_stubs_captured() {
    let case = launchctl_case();
    // The unnamed docker call is aliased with the rest and then dropped, as Python drops it.
    let same = "uid=\"$(/usr/bin/id -u)\"\n\
                docker ps\n\
                launchctl bootstrap \"gui/$uid\" \"$HOME/Library/LaunchAgents/probe.plist\"\n";
    let replayed = replay(&case, same).await;
    assert!(
        matches!(replayed, Ok(Replay::Match)),
        "a live run whose aliased launchctl argv equals the recording does not match: {replayed:?}"
    );

    let other = "launchctl bootstrap gui/0 /tmp/other.plist\n";
    let replayed = replay(&case, other).await;
    assert!(
        matches!(&replayed, Ok(Replay::Diff { pointer }) if pointer.contains("side_effects")),
        "a live run whose launchctl argv differs from the recording is not a side-effect \
         difference, so the recorded argv was echoed: {replayed:?}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_live_cli_run_is_compared_on_the_db_delta_of_its_run_database() {
    let (effects, _) = v3_case("config_values_patch.json");
    let case = quiet_case(effects["db_delta"].clone(), json!([]));
    // The probe writes nothing, so its run database cannot have the recorded changes.
    let replayed = replay(&case, "exit 0\n").await;
    let echoed = match &replayed {
        Ok(Replay::Diff { pointer }) => !pointer.contains("db_delta"),
        Ok(_) => true,
        Err(error) => {
            let detail = error.to_string();
            !(detail.contains(&case.name) && detail.contains("db_delta"))
        }
    };
    assert!(
        !echoed,
        "a live run that changed no row is neither a db_delta difference nor a loud db_delta \
         failure naming the case, so the recorded db_delta was echoed: {replayed:?}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_cli_file_capture_root_replaced_during_the_run_fails_the_case_loudly() {
    let case = quiet_case(
        json!([]),
        json!([{
            "channel": "cli_files_write",
            "match": {"root": "cwd", "glob": "**/*"},
            "normalizers": {},
            "recorded": [],
        }]),
    );
    // The child swaps its cwd, the armed capture root, for a symbolic link to a directory of
    // its own sandbox, so the root is no longer the canonical directory the capture armed on.
    let body = "root=\"$PWD\"\n\
                /bin/mkdir \"$HOME/elsewhere\"\n\
                cd /\n\
                /bin/rm -rf \"$root\"\n\
                /bin/ln -s \"$HOME/elsewhere\" \"$root\"\n";
    let replayed = replay(&case, body).await;
    let loud = match &replayed {
        Err(error) => {
            let detail = error.to_string();
            detail.contains(&case.name) && detail.contains("capture root")
        }
        Ok(_) => false,
    };
    assert!(
        loud,
        "a capture root that stopped being canonical during the run did not fail the case \
         loudly, naming the case and its capture root: {replayed:?}"
    );
}

/// The one table a probe run database holds, with one row of every JSON form the snapshot ports.
const PROBE_TABLE: &str = "CREATE TABLE live_probe (\
     id integer PRIMARY KEY, name text, amount numeric, at_local timestamp, \
     at_whole timestamp, at_zoned timestamptz, ref uuid, body jsonb, raw bytea); \
     INSERT INTO live_probe VALUES (1, 'probe', 1.50, '2026-01-02 03:04:05.5', \
     '2026-01-02 03:04:05', '2026-01-02 03:04:05.5+00', \
     '00000000-0000-4000-8000-000000000001', '{\"k\": [1, \"v\"]}', '\\x0102')";

/// Runs `work` on a thread of its own, since the synchronous client cannot run inside a runtime.
fn on_thread<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| scope.spawn(work).join().expect("hub thread"))
}

/// A run database on the isolated test hub that `DATABASE_URL` names, accepted by the shared hub
/// guard and holding [`PROBE_TABLE`]; it is dropped with the value. `None`, after a skip line,
/// when `DATABASE_URL` is unset; a URL the guard refuses fails the test.
fn probe_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    assert_eq!(
        guard.mode,
        GuardMode::TestHub,
        "a probe run database is created only on the isolated test hub"
    );
    let run = start_run_database(&guard).expect("start a probe run database");
    on_thread(|| {
        let mut client =
            postgres::Client::connect(run.url(), postgres::NoTls).expect("probe run database");
        client
            .batch_execute(PROBE_TABLE)
            .expect("seed the probe table");
    });
    Some(run)
}

/// A case whose one `db_delta` entry reads `columns` of the probe table and records `recorded`.
fn probe_table_case(columns: Value, recorded: Value) -> Case {
    quiet_case(
        json!([{
            "table": "live_probe",
            "key": ["id"],
            "columns": columns,
            "normalizers": {},
            "order": "set",
            "recorded": recorded,
        }]),
        json!([]),
    )
}

#[test]
fn a_live_snapshot_reads_each_column_in_the_python_recorders_json_form() {
    let Some(database) = probe_database() else {
        return;
    };
    let case = probe_table_case(
        json!("all"),
        json!({"added": [], "removed": [], "changed": []}),
    );
    let url = database.url().to_owned();
    let tables = super::live::snapshot_tables(&case, &url).expect("snapshot");
    let row = &tables[0][0];
    let columns: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(
        columns,
        [
            "id", "name", "amount", "at_local", "at_whole", "at_zoned", "ref", "body", "raw"
        ],
        "a snapshot row does not keep the table's column order"
    );
    let plain: Map<String, Value> = row
        .iter()
        .filter(|(column, _)| *column != "at_zoned")
        .map(|(column, value)| (column.clone(), value.clone()))
        .collect();
    assert_eq!(
        Value::Object(plain),
        json!({
            "id": 1,
            "name": "probe",
            "amount": "1.50",
            "at_local": "2026-01-02T03:04:05.500000",
            "at_whole": "2026-01-02T03:04:05",
            "ref": "00000000-0000-4000-8000-000000000001",
            "body": {"k": [1, "v"]},
            "raw": "\\x0102",
        }),
        "a snapshot value is not in the JSON form Python's json_form gives it"
    );
    let zoned = row["at_zoned"].as_str().unwrap_or_default();
    assert!(
        zoned.contains(":04:05.500000") && zoned.chars().nth(26).is_some_and(|c| "+-".contains(c)),
        "a timestamptz is not in Python's isoformat with microseconds and an offset: {zoned:?}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_live_cli_run_matches_or_differs_on_the_rows_its_run_database_holds() {
    let Some(database) = probe_database() else {
        return;
    };
    let url = database.url().to_owned();
    let unchanged = probe_table_case(
        json!(["id", "name"]),
        json!({"added": [], "removed": [], "changed": []}),
    );
    let replayed = replay_on(&unchanged, "exit 0\n", &url).await;
    assert!(
        matches!(replayed, Ok(Replay::Match)),
        "a live run that left its run database's table as recorded does not match: {replayed:?}"
    );

    let ghost = probe_table_case(
        json!(["id", "name"]),
        json!({"added": [{"id": 2, "name": "ghost"}], "removed": [], "changed": []}),
    );
    let replayed = replay_on(&ghost, "exit 0\n", &url).await;
    assert!(
        matches!(&replayed, Ok(Replay::Diff { pointer }) if pointer.contains("db_delta")),
        "a live run whose run database never gained the recorded row is not a db_delta \
         difference: {replayed:?}"
    );
}

const PROBE_FILE: &str = "live-cli-probe.txt";

fn probe_effects(recorded: Value) -> Value {
    json!([{
        "channel": "cli_files_write",
        "match": {"root": "cwd", "glob": PROBE_FILE},
        "normalizers": {},
        "recorded": recorded,
    }])
}

#[tokio::test]
#[cfg(unix)]
async fn live_cli_captures_file_and_row_changes_from_one_child() {
    let Some(database) = probe_database() else {
        return;
    };
    // Resolve the actual client outside the sealed PATH, where psql is a recorder stub.
    let psql = std::env::split_paths(&std::env::var_os("PATH").expect("test PATH"))
        .filter(|path| path.is_absolute())
        .map(|path| path.join("psql"))
        .find(|path| path.is_file())
        .expect("psql on test PATH");
    let shell_quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let body = format!(
        "set -e\nprintf 'fixture' > {PROBE_FILE}\n{} --no-psqlrc --quiet --dbname {} \
         --command 'INSERT INTO live_probe (id, name) VALUES (2, $$fixture$$)'\n",
        shell_quote(psql.to_str().expect("UTF-8 psql path")),
        shell_quote(database.url()),
    );
    let case = |row: &str, file: &str| {
        quiet_case(
            json!([{
                "table": "live_probe", "key": ["id"], "columns": ["id", "name"],
                "normalizers": {}, "order": "set",
                "recorded": {"added": [{"id": 2, "name": row}], "removed": [], "changed": []},
            }]),
            probe_effects(json!([{"change": "created", "path": file}])),
        )
    };
    let fixture = case("fixture", PROBE_FILE);
    let temp = tempfile::tempdir().expect("probe dir");
    let mut transports = transports_for(probe(temp.path(), "gobby-live-probe", &body));
    transports.cli_database_url = Some(database.url().to_owned());
    let window = open_window();
    let observed = observe(&fixture, temp.path(), &window, &transports)
        .await
        .expect("one sealed child ran");
    assert_eq!(observed.response["exit"], 0);
    assert_eq!(
        observed.db_delta[0]["added"],
        json!([{"id": 2, "name": "fixture"}])
    );
    assert_eq!(
        observed.side_effects[0],
        json!([{"change": "created", "path": PROBE_FILE}])
    );
    assert!(matches!(
        classify(&fixture, &no_waivers(), &observed, &window),
        Ok(Replay::Match)
    ));
    for (alternate, expected_pointer) in [
        (case("ghost", PROBE_FILE), "db_delta"),
        (case("fixture", "ghost.txt"), "side_effects"),
    ] {
        assert!(matches!(
            classify(&alternate, &no_waivers(), &observed, &window),
            Ok(Replay::Diff {pointer}) if pointer.contains(expected_pointer)
        ));
    }
}

#[test]
fn live_file_capture_requires_an_observed_slot() {
    let case = quiet_case(json!([]), probe_effects(json!([])));
    let result = super::live::side_effects(&case, &[], &[]);
    assert!(
        matches!(result, Err(DriverError::Shape(ref detail)) if detail.contains("cli_files_write"))
    );
}

#[test]
#[cfg(unix)]
fn the_existing_live_observer_refuses_every_operator_port() {
    let temp = tempfile::tempdir().expect("launch marker directory");
    let binary = probe(temp.path(), "launch-probe", ": > \"${0}.started\"\n");
    let marker = binary.with_extension("started");
    let mut transports = transports_for(binary);
    let case = quiet_case(json!([]), json!([]));
    let window = open_window();
    let mut failed = Vec::new();
    for port in [60887, 60888, 60889] {
        transports.cli_daemon_url = Some(format!("http://127.0.0.1:{port}"));
        let result = super::observe_cli(&case, &window, &transports);
        let refused = matches!(result, Err(DriverError::Shape(ref detail)) if detail.contains("operator daemon"));
        let started = marker.exists();
        if started {
            std::fs::remove_file(&marker).expect("reset launch marker");
        }
        if !refused || started {
            failed.push((port, refused, started));
        }
    }
    assert!(
        failed.is_empty(),
        "operator port refusal failed: {failed:?}"
    );
}

#[test]
#[cfg(not(unix))]
fn the_endpoint_guard_refuses_every_operator_port() {
    for port in [60887, 60888, 60889] {
        let url = format!("http://127.0.0.1:{port}");
        let error = super::daemon_endpoint(&url).expect_err("operator port");
        assert!(matches!(error, DriverError::Shape(detail) if detail.contains("operator daemon")));
    }
}
