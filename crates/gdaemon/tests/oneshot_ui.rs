//! `gdaemon ui`, against a run database and a stand-in `tailscale`.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::fixture_database::ready_database;

const NODE_STATUS: &str =
    r#"{"BackendState":"Running","CurrentTailnet":{},"Self":{"DNSName":"node.example.ts.net."}}"#;
const RESET: &str = "cli_v1b_ui_reset";
const UI_ROUTE: &str = "serve / http://localhost:61887\n";
const MCP_ROUTE: &str = "serve /mcp http://localhost:61887/mcp\n";
const FUNNEL_ROUTE: &str = "funnel /mcp http://localhost:61887/mcp\n";

/// Keeps one route per port in `routes`, writes every call to `calls`, and refuses a change
/// while the file `refuse` exists.
const TAILSCALE: &str = r#"#!/bin/sh
set -eu
cd "${0%/*}"
printf '%s\n' "$*" >> calls
case "$*" in
    'status --json')
        /bin/cat node.json
        exit ;;
    'serve status --json')
        tcp= web= funnel= comma= funnel_comma=
        for file in routes/*; do
            [ -f "$file" ] || continue
            port=${file#routes/}
            host="node.example.ts.net:$port"
            read -r verb path target < "$file"
            tcp="$tcp$comma\"$port\": {\"HTTPS\": true}"
            web="$web$comma\"$host\": {\"Handlers\": {\"$path\": {\"Proxy\": \"$target\"}}}"
            comma=,
            if [ "$verb" = funnel ]; then
                funnel="$funnel$funnel_comma\"$host\": true"
                funnel_comma=,
            fi
        done
        printf '{"TCP": {%s}, "Web": {%s}, "AllowFunnel": {%s}}\n' "$tcp" "$web" "$funnel"
        exit ;;
esac
if [ -e refuse ]; then
    printf '%s\n' 'fixture refused route' >&2
    exit 1
fi
verb=$1
for word do
    case "$word" in
        --https=*) port=${word#*=} ;;
        --set-path=*) path=${word#*=} ;;
    esac
    target=$word
done
if [ "$target" = off ]; then
    /bin/rm "routes/$port"
else
    printf '%s %s %s\n' "$verb" "$path" "$target" > "routes/$port"
fi
"#;

struct World {
    database: RunDatabase,
    root: TempDir,
}

impl World {
    fn new(seed: &str) -> Self {
        let world = Self {
            database: ready_database().expect("run database"),
            root: tempfile::tempdir().expect("temporary folder"),
        };
        for folder in ["home", "cwd", "tailscale/routes"] {
            fs::create_dir_all(world.path(folder)).expect("fixture folder");
        }
        let bootstrap = world.path("home/bootstrap.yaml");
        let contents = format!(
            "mode: standalone\ndatabase_url: {}\ndaemon_port: 61887\nwebsocket_port: 61888\n\
             ui_port: 61889\n",
            world.database.url()
        );
        fs::write(&bootstrap, contents).expect("bootstrap.yaml");
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
        let tailscale = world.path("tailscale/tailscale");
        fs::write(&tailscale, TAILSCALE).expect("stand-in tailscale");
        fs::set_permissions(&tailscale, fs::Permissions::from_mode(0o700)).expect("mode");
        world.node(NODE_STATUS);
        world.seed(seed);
        world
    }

    /// The real path, because the one-shot sees its working folder without symbolic links.
    fn path(&self, below: &str) -> PathBuf {
        let root = self.root.path().canonicalize().expect("real path");
        root.join(below)
    }

    fn node(&self, status: &str) {
        fs::write(self.path("tailscale/node.json"), status).expect("node.json");
    }

    fn sql(&self, statements: &str) {
        connect_readwrite_without_grant(self.database.url())
            .and_then(|mut client| Ok(client.batch_execute(statements)?))
            .expect("fixture statements");
    }

    fn seed(&self, name: &str) {
        let file = contracts().join("seeds").join(format!("{name}.sql"));
        self.sql(&fs::read_to_string(file).expect("seed"));
    }

    fn set(&self, key: &str, value: &Value) {
        connect_readwrite_without_grant(self.database.url())
            .and_then(|mut client| {
                Ok(client.execute(
                    "INSERT INTO config_store (key, value, revision) \
                     SELECT $1, $2, revision FROM config_state \
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[&key, &value.to_string()],
                )?)
            })
            .expect("setting");
    }

    /// The recorded exposures: `UI mode, UI port, MCP mode, MCP port` by key.
    fn recorded(&self) -> BTreeMap<String, String> {
        connect_readwrite_without_grant(self.database.url())
            .and_then(|mut client| {
                Ok(client.query(
                    "SELECT key, value FROM config_store \
                     WHERE starts_with(key, 'ui_exposure.') OR starts_with(key, 'mcp_exposure.')",
                    &[],
                )?)
            })
            .expect("recorded exposures")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }

    fn run(&self, words: &[&str]) -> (i32, String, String) {
        let output = Command::cargo_bin("gdaemon")
            .expect("gdaemon")
            .arg("ui")
            .args(words)
            .current_dir(self.path("cwd"))
            .env("PATH", self.path("tailscale"))
            .env("HOME", self.path("home"))
            .env("GOBBY_HOME", self.path("home"))
            .env("GOBBY_DATABASE_URL", self.database.url())
            .env("DATABASE_URL", self.database.url())
            // The stand-in is the only tailscale that this child can start.
            .env_remove("GOBBY_TEST_PROTECT")
            .env_remove("GOBBY_PACKAGE_WEB_DIR")
            .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
            .env_remove("GOBBY_AGENT_RUN_ID")
            .env_remove("GOBBY_MANAGED_EXECUTION_ID")
            .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
            .env_remove("GOBBY_AGENT_API_TOKEN")
            .timeout(Duration::from_secs(30))
            .output()
            .expect("run gdaemon ui");
        (
            output.status.code().expect("exit code"),
            String::from_utf8(output.stdout).expect("stdout"),
            String::from_utf8(output.stderr).expect("stderr"),
        )
    }

    #[track_caller]
    fn succeeds(&self, words: &[&str], stdout: &str) {
        assert_eq!(
            self.run(words),
            (0, stdout.to_owned(), String::new()),
            "{words:?}"
        );
    }

    #[track_caller]
    fn fails(&self, words: &[&str], error: &str) {
        assert_eq!(
            self.run(words),
            (1, String::new(), format!("Error: {error}\n")),
            "{words:?}"
        );
    }

    fn put_route(&self, port: u16, route: &str) {
        fs::write(self.path(&format!("tailscale/routes/{port}")), route).expect("route");
    }

    fn routes(&self) -> BTreeMap<String, String> {
        fs::read_dir(self.path("tailscale/routes"))
            .expect("routes")
            .map(|entry| {
                let entry = entry.expect("route");
                let name = entry.file_name().into_string().expect("port");
                (name, fs::read_to_string(entry.path()).expect("route"))
            })
            .collect()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.path("tailscale/calls")).unwrap_or_default()
    }

    fn finish(self) {
        self.database.teardown().expect("drop the run database");
    }
}

fn contracts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn rows(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn recordings_replay() {
    let world = World::new(RESET);
    world.node("no json");
    for name in [
        "expose_no_tailscale_state",
        "mcp_expose_no_tailscale_state",
        "unexpose_no_tailscale_state",
        "mcp_unexpose_forget",
        "mcp_unexpose_none_recorded",
        "unexpose_forget",
    ] {
        let file = contracts().join(format!("cli_v1b_ui_{name}.json"));
        let golden: Value =
            serde_json::from_slice(&fs::read(file).expect("recording")).expect("JSON");
        let seed = golden["seed"][0]["sql"].as_str().expect("seed");
        world.seed(seed.trim_end_matches(".sql"));
        let before = world.recorded();
        let calls_before = world.calls().len();

        let argv: Vec<&str> = golden["invocation"]["argv"]
            .as_array()
            .expect("argv")
            .iter()
            .map(|word| word.as_str().expect("word"))
            .collect();
        let (exit, stdout, stderr) = world.run(&argv[1..]);
        assert_eq!(
            json!({"exit": exit, "stdout": stdout, "stderr": stderr}),
            golden["response"],
            "{name}"
        );

        let after = world.recorded();
        assert!(before.keys().eq(after.keys()), "{name}: {after:?}");
        let changed: Vec<&String> = after
            .iter()
            .filter(|(key, value)| before.get(*key) != Some(*value))
            .map(|(key, _)| key)
            .collect();
        let recorded = &golden["db_delta"][0]["recorded"]["changed"];
        let recorded: Vec<&str> = recorded
            .as_array()
            .into_iter()
            .flatten()
            .map(|change| change["key"]["key"].as_str().expect("key"))
            .collect();
        assert_eq!(changed, recorded, "{name}");
        let calls = if name.ends_with("no_tailscale_state") {
            "status --json\n"
        } else {
            ""
        };
        assert_eq!(&world.calls()[calls_before..], calls, "{name}");
    }
    world.finish();
}

#[test]
fn the_ui_route_is_served_moved_and_removed() {
    let world = World::new(RESET);
    world.succeeds(
        &["expose"],
        "Web UI exposed at https://node.example.ts.net/\n",
    );
    assert_eq!(world.routes(), rows(&[("443", UI_ROUTE)]));
    // Port 443 is the default, and the writer stores no row for an unchanged value.
    assert_eq!(
        world.recorded(),
        rows(&[("ui_exposure.mode", "\"tailnet\"")])
    );

    world.succeeds(
        &["expose", "--port", "8443"],
        "Web UI exposed at https://node.example.ts.net:8443/\n",
    );
    assert_eq!(world.routes(), rows(&[("8443", UI_ROUTE)]));
    assert_eq!(world.recorded()["ui_exposure.port"], "8443");

    world.succeeds(&["unexpose"], "Web UI exposure disabled.\n");
    assert!(world.routes().is_empty());
    assert_eq!(
        world.recorded(),
        rows(&[
            ("ui_exposure.mode", "\"off\""),
            ("ui_exposure.port", "8443")
        ])
    );
    world.finish();
}

#[test]
fn the_mcp_route_changes_mode_and_is_removed() {
    let world = World::new(RESET);
    for (words, route, mode) in [
        (
            &["mcp-expose", "--port", "8443"][..],
            MCP_ROUTE,
            "\"tailnet\"",
        ),
        (
            &["mcp-expose", "--port", "8443", "--funnel"][..],
            FUNNEL_ROUTE,
            "\"funnel\"",
        ),
    ] {
        world.succeeds(
            words,
            "MCP exposed at https://node.example.ts.net:8443/mcp\n\
             Restart the daemon ('gobby restart') to admit this node's name on /mcp.\n",
        );
        assert_eq!(world.routes(), rows(&[("8443", route)]));
        assert_eq!(
            world.recorded(),
            rows(&[("mcp_exposure.mode", mode), ("mcp_exposure.port", "8443")])
        );
    }

    world.succeeds(
        &["mcp-unexpose"],
        "MCP exposure disabled.\n\
         Restart the daemon ('gobby restart') to drop the /mcp Host allowance.\n",
    );
    assert!(world.routes().is_empty());
    assert_eq!(world.recorded()["mcp_exposure.mode"], "\"off\"");
    world.finish();
}

/// Neither the routes nor the recorded choices change.
#[test]
fn a_refused_change_leaves_everything_alone() {
    let world = World::new(RESET);
    world.fails(
        &["mcp-expose", "--funnel", "--port", "8000"],
        "mcp_exposure.port 8000 cannot be published with Funnel; use 443, 8443 or 10000",
    );
    assert_eq!(world.calls(), "");

    world.set("mcp_exposure.mode", &json!("funnel"));
    world.set("mcp_exposure.port", &json!(8443));
    let recorded = world.recorded();
    world.fails(
        &["expose", "--port", "8443"],
        "ui_exposure.port 8443 is the Funnel port for /mcp; the tailnet UI must use a \
         different port",
    );
    assert_eq!(world.calls(), "");

    let foreign = "serve / http://localhost:9000\n";
    world.put_route(443, foreign);
    world.fails(
        &["expose"],
        "the Tailscale HTTPS / handler on port 443 is owned by another proxy",
    );
    assert_eq!(world.routes(), rows(&[("443", foreign)]));

    fs::write(world.path("tailscale/refuse"), "").expect("refuse changes");
    world.fails(
        &["expose", "--port", "10000"],
        "tailscale command failed: exit code 1",
    );
    assert_eq!(world.routes(), rows(&[("443", foreign)]));
    assert_eq!(world.recorded(), recorded);
    world.finish();
}

#[test]
fn an_unrecorded_change_is_taken_back() {
    let world = World::new("cli_v1b_ui_exposed");
    world.put_route(443, UI_ROUTE);
    let recorded = world.recorded();
    world.sql(
        "ALTER TABLE config_store ADD CONSTRAINT fixture_refuses_changes CHECK \
         (key NOT IN ('ui_exposure.mode', 'ui_exposure.port') OR value IN ('\"tailnet\"', '443'))",
    );
    for words in [&["expose", "--port", "8443"][..], &["unexpose"][..]] {
        let before = world.calls().len();
        world.fails(words, "the hub is unavailable");
        // The route had been changed before the hub refused the row.
        assert!(world.calls()[before..].contains(" off\n"), "{words:?}");
        assert_eq!(world.routes(), rows(&[("443", UI_ROUTE)]), "{words:?}");
        assert_eq!(world.recorded(), recorded, "{words:?}");
    }
    world.finish();
}

#[test]
fn the_exposure_status_names_live_and_degraded_routes() {
    let world = World::new(RESET);
    world.succeeds(
        &["exposure-status"],
        "Web UI exposure: off\nMCP exposure: off\n",
    );

    for (key, value) in [
        ("ui_exposure.mode", json!("tailnet")),
        ("ui_exposure.port", json!(443)),
        ("mcp_exposure.mode", json!("funnel")),
        ("mcp_exposure.port", json!(8443)),
    ] {
        world.set(key, &value);
    }
    let recorded = world.recorded();
    world.put_route(8443, FUNNEL_ROUTE);
    let mcp = "MCP exposure: funnel (https://node.example.ts.net:8443/mcp; Funnel on)\n";
    world.succeeds(
        &["exposure-status"],
        &format!(
            "Web UI exposure: tailnet (degraded: HTTPS / handler is missing on port 443; \
             Funnel off)\n{mcp}"
        ),
    );
    world.put_route(443, UI_ROUTE);
    let routes = world.routes();
    world.succeeds(
        &["exposure-status"],
        &format!("Web UI exposure: tailnet (https://node.example.ts.net/; Funnel off)\n{mcp}"),
    );

    world.node("no json");
    let unread = "(degraded: tailscale returned malformed JSON; Funnel unknown)\n";
    world.succeeds(
        &["exposure-status"],
        &format!("Web UI exposure: tailnet {unread}MCP exposure: funnel {unread}"),
    );
    assert_eq!(world.routes(), routes);
    assert_eq!(world.recorded(), recorded);
    world.finish();
}

#[test]
fn the_settings_name_the_folders_ports_and_log() {
    let world = World::new(RESET);
    let settings = || {
        let (exit, stdout, stderr) = world.run(&["settings"]);
        assert_eq!((exit, stderr.as_str()), (0, ""));
        serde_json::from_str::<Value>(&stdout).expect("settings JSON")
    };
    let mut expected = json!({
        "enabled": false,
        "mode": "auto",
        "host": "localhost",
        "port": 61889,
        "web_dir": null,
        "previous_web_dir": null,
        "log_file": world.path("home/logs/ui.log"),
        "daemon_port": 61887,
        "ws_port": 61888,
    });
    assert_eq!(settings(), expected);

    // The working folder becomes a Gobby checkout.
    fs::create_dir_all(world.path("cwd/src/gobby/install/shared")).expect("checkout");
    fs::write(world.path("cwd/pyproject.toml"), "name = \"gobby\"\n").expect("pyproject.toml");
    for folder in ["cwd/web", "configured"] {
        fs::create_dir_all(world.path(folder)).expect("web folder");
        fs::write(world.path(folder).join("package.json"), "{}").expect("package.json");
    }
    expected["web_dir"] = json!(world.path("cwd/web"));
    expected["previous_web_dir"] = json!(world.path("cwd/web"));
    assert_eq!(settings(), expected);

    for (key, value) in [
        ("ui.enabled", json!(true)),
        ("ui.mode", json!("dev")),
        ("ui.host", json!("127.0.0.1")),
        ("ui.web_dir", json!(world.path("configured"))),
        ("logging.dir", json!(world.path("logs"))),
    ] {
        world.set(key, &value);
    }
    expected["enabled"] = json!(true);
    expected["mode"] = json!("dev");
    expected["host"] = json!("127.0.0.1");
    expected["web_dir"] = json!(world.path("configured"));
    expected["log_file"] = json!(world.path("logs/ui.log"));
    assert_eq!(settings(), expected);

    // `gobby ui stop` works without the hub.
    fs::remove_file(world.path("home/bootstrap.yaml")).expect("remove bootstrap.yaml");
    world.fails(&["settings"], "bootstrap.yaml cannot be read");
    let folder = json!(world.path("cwd/web"));
    world.succeeds(&["previous-web-dir"], &format!("{folder}\n"));
    assert_eq!(world.calls(), "");
    world.finish();
}
