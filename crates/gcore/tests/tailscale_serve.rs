//! Reconciling the recorded Tailscale serve routes.

#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::{env, fs, thread};

use gobby_core::tailscale::serve::{
    ExposureRoute, McpMode, reconcile_exposures, remove_route, replace_route, route_status,
};
use tempfile::TempDir;

const NODE_STATUS: &str =
    r#"{"BackendState":"Running","CurrentTailnet":{},"Self":{"DNSName":"node.example.ts.net."}}"#;
const UI_APPLIED: &str = r#"{
    "TCP": {"443": {"HTTPS": true}},
    "Web": {"node.example.ts.net:443": {"Handlers": {"/": {"Proxy": "http://localhost:60887"}}}}
}"#;
const MCP_APPLIED: &str = r#"{
    "TCP": {"8443": {"HTTPS": true}},
    "Web": {"node.example.ts.net:8443": {"Handlers": {"/mcp": {"Proxy": "http://localhost:60887/mcp"}}}}
}"#;
const FUNNEL_APPLIED: &str = r#"{
    "TCP": {"8443": {"HTTPS": true}},
    "Web": {"node.example.ts.net:8443": {"Handlers": {"/mcp": {"Proxy": "http://localhost:60887/mcp"}}}},
    "AllowFunnel": {"node.example.ts.net:8443": true}
}"#;
const FOREIGN_UI: &str = r#"{
    "TCP": {"443": {"HTTPS": true}},
    "Web": {"node.example.ts.net:443": {"Handlers": {"/": {"Proxy": "http://localhost:9000"}}}}
}"#;

struct FakeTailscale(TempDir);

impl FakeTailscale {
    fn new(current: &str, applied: &str, refused_argument: &str) -> Self {
        let fake = Self(tempfile::tempdir().unwrap());
        let directory = fake.0.path();
        for (file, contents) in [
            ("node.json", NODE_STATUS),
            ("current.json", current),
            ("applied.json", applied),
            ("refused-argument", refused_argument),
            ("mutations", ""),
        ] {
            fs::write(directory.join(file), contents).unwrap();
        }
        let command = fake.command();
        fs::write(
            &command,
            r#"#!/bin/sh
set -eu
cd "${0%/*}"
case "$*" in
    'status --json') /bin/cat node.json ;;
    'serve status --json') /bin/cat current.json ;;
    *)
        printf '%s\n' "$*" >> mutations
        refused_argument=$(/bin/cat refused-argument)
        if [ -n "$refused_argument" ]; then
            for arg do
                if [ "$arg" = "$refused_argument" ]; then
                    printf '%s\n' 'fixture refused route' >&2
                    exit 1
                fi
            done
        fi
        case "$*" in
            *' off') printf '%s\n' '{}' > current.json ;;
            *) /bin/cp applied.json current.json ;;
        esac
        ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700)).unwrap();
        fake
    }

    fn command(&self) -> PathBuf {
        self.0.path().join("tailscale")
    }

    fn mutations(&self) -> String {
        fs::read_to_string(self.0.path().join("mutations")).unwrap()
    }
}

const DAEMON_PORT: u16 = 60887;
const UI_COMMAND: &str = "serve --yes --bg --https=443 --set-path=/ http://localhost:60887\n";
const MCP_COMMAND: &str =
    "serve --yes --bg --https=8443 --set-path=/mcp http://localhost:60887/mcp\n";

// Re-run only this test when it needs a different protection setting. Changing
// the child environment keeps other tests in the suite protected.
fn rerun_with_protection(value: Option<&str>) -> bool {
    const PROTECT: &str = "GOBBY_TEST_PROTECT";
    if env::var_os(PROTECT).as_deref() == value.map(OsStr::new) {
        return false;
    }

    let thread = thread::current();
    let test = thread.name().expect("libtest thread has the test name");
    let mut child = Command::new(env::current_exe().expect("locate the suite test binary"));
    child.args(["--exact", test, "--nocapture"]);
    if let Some(value) = value {
        child.env(PROTECT, value);
    } else {
        child.env_remove(PROTECT);
    }
    let output = child.output().expect("run the isolated Tailscale fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("running 1 test\n"),
        "{test} in the fixture process exited {}\n{stdout}\n{stderr}",
        output.status
    );
    true
}

#[test]
fn reconcile_applies_only_missing_routes() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new("{}", UI_APPLIED, "");
    let command = fake.command();

    let first = reconcile_exposures(&command, DAEMON_PORT, Some(443), None);
    assert_eq!(first.len(), 1);
    assert!(first[0].as_ref().unwrap().changed);
    assert_eq!(fake.mutations(), UI_COMMAND);

    let second = reconcile_exposures(&command, DAEMON_PORT, Some(443), None);
    assert_eq!(second.len(), 1);
    assert!(!second[0].as_ref().unwrap().changed);
    assert_eq!(fake.mutations(), UI_COMMAND);
}

#[test]
fn a_foreign_route_is_never_replaced() {
    let fake = FakeTailscale::new(FOREIGN_UI, UI_APPLIED, "");

    let results = reconcile_exposures(&fake.command(), DAEMON_PORT, Some(443), None);
    assert_eq!(results.len(), 1);
    let error = results[0].as_ref().unwrap_err().to_string();
    assert!(error.contains("owned by another proxy"), "{error}");
    assert!(fake.mutations().is_empty());
}

#[test]
fn a_failed_route_does_not_block_the_next() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new("{}", MCP_APPLIED, "--set-path=/");

    let results = reconcile_exposures(
        &fake.command(),
        DAEMON_PORT,
        Some(443),
        Some((McpMode::Tailnet, 8443)),
    );
    assert_eq!(results.len(), 2);
    let error = results[0].as_ref().unwrap_err().to_string();
    assert!(error.contains("exit code 1"), "{error}");
    assert!(results[1].as_ref().unwrap().changed);
    assert_eq!(fake.mutations(), [UI_COMMAND, MCP_COMMAND].concat());
}

#[test]
fn funnel_never_publishes_a_ui_handler() {
    let fake = FakeTailscale::new(UI_APPLIED, MCP_APPLIED, "");

    let results = reconcile_exposures(
        &fake.command(),
        DAEMON_PORT,
        None,
        Some((McpMode::Funnel, 443)),
    );
    assert_eq!(results.len(), 1);
    let error = results[0].as_ref().unwrap_err().to_string();
    assert!(error.contains("non-/mcp route"), "{error}");
    assert!(fake.mutations().is_empty());
}

#[test]
fn verification_failure_leaves_a_foreign_replacement_alone() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new("{}", FOREIGN_UI, "");

    let results = reconcile_exposures(&fake.command(), DAEMON_PORT, Some(443), None);
    assert_eq!(results.len(), 1);
    let error = results[0].as_ref().unwrap_err().to_string();
    assert!(error.contains("did not install the expected"), "{error}");
    assert_eq!(fake.mutations(), UI_COMMAND);
}

#[test]
fn funnel_installs_only_the_mcp_path() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new("{}", FUNNEL_APPLIED, "");

    let results = reconcile_exposures(
        &fake.command(),
        DAEMON_PORT,
        None,
        Some((McpMode::Funnel, 8443)),
    );
    assert_eq!(results.len(), 1);
    let installed = results[0].as_ref().unwrap();
    assert!(installed.enabled && installed.changed && installed.funnel);
    assert_eq!(
        installed.url.as_deref(),
        Some("https://node.example.ts.net:8443/mcp")
    );
    assert_eq!(
        fake.mutations(),
        "funnel --bg --https=8443 --set-path=/mcp http://localhost:60887/mcp\n"
    );
}

#[test]
fn removal_restores_the_old_route_when_persistence_fails() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new(UI_APPLIED, UI_APPLIED, "");
    let command = fake.command();

    let error = remove_route(
        &command,
        DAEMON_PORT,
        ExposureRoute::Ui { port: 443 },
        || Err("fixture could not record removal".into()),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "fixture could not record removal");
    assert_eq!(
        fake.mutations(),
        ["serve --yes --https=443 --set-path=/ off\n", UI_COMMAND].concat()
    );
    let results = reconcile_exposures(&command, DAEMON_PORT, Some(443), None);
    assert_eq!(results.len(), 1);
    assert!(!results[0].as_ref().unwrap().changed);
}

const UI: ExposureRoute = ExposureRoute::Ui { port: 443 };
const MOVED_UI: ExposureRoute = ExposureRoute::Ui { port: 8443 };
const MCP: ExposureRoute = ExposureRoute::Mcp {
    mode: McpMode::Tailnet,
    port: 8443,
};
const FUNNEL: ExposureRoute = ExposureRoute::Mcp {
    mode: McpMode::Funnel,
    port: 8443,
};
const MOVED_UI_APPLIED: &str = r#"{
    "TCP": {"8443": {"HTTPS": true}},
    "Web": {"node.example.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://localhost:60887"}}}}
}"#;
const UI_REMOVED: &str = "serve --yes --https=443 --set-path=/ off\n";
const MOVED_UI_COMMAND: &str =
    "serve --yes --bg --https=8443 --set-path=/ http://localhost:60887\n";

#[test]
fn a_new_port_removes_the_recorded_route_first() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new(UI_APPLIED, MOVED_UI_APPLIED, "");
    let mut mutations_when_recorded = None;

    let moved = replace_route(&fake.command(), DAEMON_PORT, Some(UI), MOVED_UI, || {
        mutations_when_recorded = Some(fake.mutations());
        Ok(())
    })
    .unwrap();
    assert!(moved.changed);
    assert_eq!(
        moved.url.as_deref(),
        Some("https://node.example.ts.net:8443/")
    );
    assert_eq!(fake.mutations(), [UI_REMOVED, MOVED_UI_COMMAND].concat());
    assert_eq!(mutations_when_recorded, Some(fake.mutations()));
}

#[test]
fn a_new_mode_on_the_same_port_replaces_the_route() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new(MCP_APPLIED, FUNNEL_APPLIED, "");

    let published =
        replace_route(&fake.command(), DAEMON_PORT, Some(MCP), FUNNEL, || Ok(())).unwrap();
    assert!(published.changed && published.funnel);
    assert_eq!(
        fake.mutations(),
        "serve --yes --https=8443 --set-path=/mcp off\n\
         funnel --bg --https=8443 --set-path=/mcp http://localhost:60887/mcp\n"
    );
}

#[test]
fn an_unchanged_route_is_only_recorded() {
    let fake = FakeTailscale::new(UI_APPLIED, UI_APPLIED, "");
    let mut recorded = false;

    let kept = replace_route(&fake.command(), DAEMON_PORT, Some(UI), UI, || {
        recorded = true;
        Ok(())
    })
    .unwrap();
    assert!(recorded && !kept.changed);
    assert!(fake.mutations().is_empty());
}

#[test]
fn a_refused_replacement_restores_the_recorded_route() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new(UI_APPLIED, UI_APPLIED, "--https=8443");

    let error = replace_route(&fake.command(), DAEMON_PORT, Some(UI), MOVED_UI, || {
        panic!("a refused route must not be recorded")
    })
    .unwrap_err()
    .to_string();
    assert!(error.contains("exit code 1"), "{error}");
    assert_eq!(
        fake.mutations(),
        [UI_REMOVED, MOVED_UI_COMMAND, UI_COMMAND].concat()
    );
    assert!(
        route_status(&fake.command(), DAEMON_PORT, UI)
            .result
            .is_ok()
    );
}

#[test]
fn an_unrecorded_replacement_is_taken_back() {
    if rerun_with_protection(None) {
        return;
    }
    let fake = FakeTailscale::new(UI_APPLIED, MOVED_UI_APPLIED, "");

    let error = replace_route(&fake.command(), DAEMON_PORT, Some(UI), MOVED_UI, || {
        Err("fixture could not record the route".into())
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "fixture could not record the route");
    assert_eq!(
        fake.mutations(),
        [
            UI_REMOVED,
            MOVED_UI_COMMAND,
            "serve --yes --https=8443 --set-path=/ off\n",
            UI_COMMAND,
        ]
        .concat()
    );
}

#[test]
fn a_foreign_handler_stops_the_replacement() {
    let fake = FakeTailscale::new(FOREIGN_UI, MOVED_UI_APPLIED, "");

    let error = replace_route(&fake.command(), DAEMON_PORT, Some(UI), MOVED_UI, || {
        panic!("a stopped replacement must not be recorded")
    })
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the Tailscale HTTPS / handler on port 443 is owned by another proxy"
    );
    assert!(fake.mutations().is_empty());
}

#[test]
fn status_names_the_live_state_without_changing_it() {
    const URL: &str = "https://node.example.ts.net:8443/mcp";
    let degraded = |reason: &str| Err(reason.to_owned());
    for (current, route, result, funnel) in [
        (MCP_APPLIED, MCP, Ok(URL.to_owned()), Some(false)),
        (FUNNEL_APPLIED, FUNNEL, Ok(URL.to_owned()), Some(true)),
        (
            "{}",
            MCP,
            degraded("HTTPS /mcp handler is missing on port 8443"),
            Some(false),
        ),
        (
            FOREIGN_UI,
            UI,
            degraded("HTTPS / handler on port 443 points to another proxy"),
            Some(false),
        ),
        (
            MCP_APPLIED,
            FUNNEL,
            degraded("Tailscale Funnel is not active on port 8443"),
            Some(false),
        ),
        (
            FUNNEL_APPLIED,
            MCP,
            degraded("Tailscale Funnel is active on port 8443, which must stay tailnet-only"),
            Some(true),
        ),
        (
            "no json",
            UI,
            degraded("tailscale returned malformed JSON"),
            None,
        ),
    ] {
        let fake = FakeTailscale::new(current, current, "");
        let status = route_status(&fake.command(), DAEMON_PORT, route);
        assert_eq!((status.result, status.funnel), (result, funnel));
        assert!(fake.mutations().is_empty());
    }
}

#[test]
fn refusals_use_the_command_line_wording() {
    let refusal = |current: &str, route| {
        let fake = FakeTailscale::new(current, current, "");
        let error = replace_route(&fake.command(), DAEMON_PORT, None, route, || Ok(()));
        assert!(fake.mutations().is_empty());
        error.unwrap_err().to_string()
    };
    assert_eq!(
        refusal(MCP_APPLIED, FUNNEL),
        "HTTPS /mcp on port 8443 is served without Funnel; run 'gobby ui mcp-unexpose' \
         before enabling Funnel"
    );
    assert_eq!(
        refusal(MOVED_UI_APPLIED, FUNNEL),
        "Funnel port 8443 would carry the non-/mcp route /; refusing"
    );
    assert_eq!(
        refusal(FUNNEL_APPLIED, MCP),
        "Tailscale Funnel is active for this node on port 8443; refusing to serve /mcp there"
    );
}

#[test]
fn test_protection_blocks_tailscale_mutations() {
    if rerun_with_protection(Some("1")) {
        return;
    }
    let fake = FakeTailscale::new("{}", UI_APPLIED, "");

    let results = reconcile_exposures(&fake.command(), DAEMON_PORT, Some(443), None);
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].as_ref().unwrap_err().to_string(),
        "Tailscale mutation blocked by GOBBY_TEST_PROTECT"
    );
    assert!(fake.mutations().is_empty());
}
