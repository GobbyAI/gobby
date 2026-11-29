//! A CLI case run against a named daemon is compared on what its run did, never on its
//! recording: the argv its stubbed tools received, the rows its run database gained or lost, and
//! the files under a capture root that stays the canonical directory the run armed it on.
//!
//! The Python recorder captures each channel live (`tests/contracts/recorder_v3.py`,
//! `recorder_v3_cli.py` and `recorder_v3_cli_fixtures.py`). Its external argv is aliased as one
//! unit with the run's text and the account uid, then kept only for the tools the side effect
//! names. Each probe is a POSIX `sh` script; it calls only the stubbed tools on the sealed `PATH`
//! and absolute system paths.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::super::corpus::{Case, parse_case};
use super::super::corpus_pilot::V3_KEY_ORDER;
use super::super::{
    DriverError, PROBE_RUN_DATABASE_URL, Replay, Transports, classify, no_waivers, observe,
    open_window, v3_case,
};

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
const TARGET_URL: &str = "http://127.0.0.1:39121";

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
async fn replay(case: &Case, body: &str) -> Result<Replay, DriverError> {
    let dir = tempfile::tempdir().expect("probe dir");
    let transports = transports_for(probe(dir.path(), "gobby-live-probe", body));
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(case, home.path(), &window, &transports).await?;
    classify(case, &no_waivers(), &observed, &window)
}

/// The case recording one `launchctl` call that names the account uid and the sealed home.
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
