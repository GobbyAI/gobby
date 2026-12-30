//! The `gobby ui` verbs against a stand-in `gdaemon` and `npm` in a temporary home.
#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::{json, Value};
use tempfile::TempDir;

use super::sessions_verbs::cli_golden::CliGolden;

/// Writes its arguments down. The exposure changes answer on both streams and exit with 3.
const GDAEMON: &str = r#"#!/bin/sh
echo "gdaemon $*" >> "$GOBBY_HOME/calls"
case "$2" in
settings) cat "$GOBBY_HOME/settings.json" ;;
previous-web-dir) cat "$GOBBY_HOME/previous-web-dir.json" ;;
exposure-status) printf 'Web UI exposure: off\nMCP exposure: off\n' ;;
*) echo "answer of $2"; echo "complaint of $2" >&2; exit 3 ;;
esac
"#;

/// Writes its arguments and folder down. It serves for a while when the file `serve` exists.
const NPM: &str = r#"#!/bin/sh
echo "npm $* in $(pwd -P) with $GOBBY_DAEMON_PORT $GOBBY_WS_PORT" >> "$GOBBY_HOME/calls"
echo "npm prints $1"
if [ -f "$GOBBY_HOME/serve" ]; then sleep 30; exit 0; fi
if [ -f "$GOBBY_HOME/exit-$1" ]; then exit "$(cat "$GOBBY_HOME/exit-$1")"; fi
exit 0
"#;

const NO_WEB_DIR: &str = "Error: web/ source tree with package.json not found. \
                          Run from a repo checkout or set ui.web_dir in config.\n";

struct Machine {
    _root: TempDir,
    home: PathBuf,
    program: PathBuf,
    protected: bool,
}

struct Answer {
    exit: i32,
    stdout: String,
    stderr: String,
}

impl Answer {
    #[track_caller]
    fn is(&self, exit: i32, stdout: &str, stderr: &str) {
        assert_eq!(
            (self.exit, self.stdout.as_str(), self.stderr.as_str()),
            (exit, stdout, stderr)
        );
    }
}

impl Machine {
    /// A home whose settings are `settings` over an enabled UI without a web folder.
    fn new(settings: Value) -> Self {
        let root = tempfile::tempdir().expect("temporary home");
        let home = root.path().canonicalize().expect("home path");
        let bin = home.join("bin");
        fs::create_dir(&bin).expect("bin");
        for (name, text) in [("gdaemon", GDAEMON), ("npm", NPM)] {
            fs::write(bin.join(name), text).expect("stand-in");
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).expect("mode");
        }
        let program = home.join("gobby");
        fs::copy(env!("CARGO_BIN_EXE_gclient"), &program).expect("copy gclient as gobby");
        let machine = Self {
            _root: root,
            home,
            program,
            protected: false,
        };
        machine.set(settings);
        machine
    }

    /// The same with a web folder whose dependencies are installed.
    fn with_web(mut settings: Value) -> Self {
        let machine = Self::new(json!({}));
        let web = machine.web();
        fs::create_dir_all(web.join("node_modules")).expect("web folder");
        fs::write(web.join("package.json"), "{}").expect("package.json");
        for lock in ["package-lock.json", "node_modules/.package-lock.json"] {
            fs::write(web.join(lock), r#"{"packages": {}}"#).expect("lock file");
        }
        settings["web_dir"] = json!(web);
        settings["previous_web_dir"] = json!(web);
        machine.set(settings);
        machine
    }

    fn set(&self, changes: Value) {
        let mut settings = json!({
            "enabled": true,
            "mode": "auto",
            "host": "127.0.0.1",
            "port": 61003,
            "web_dir": null,
            "previous_web_dir": null,
            "log_file": self.home.join("logs/ui.log"),
            "daemon_port": 61001,
            "ws_port": 61002,
        });
        for (name, value) in changes.as_object().expect("settings object") {
            settings[name] = value.clone();
        }
        fs::write(self.home.join("settings.json"), settings.to_string()).expect("settings");
        let folder = settings["previous_web_dir"].to_string();
        fs::write(self.home.join("previous-web-dir.json"), folder).expect("web folder");
    }

    /// Without its hub, `gdaemon` cannot answer `ui settings`.
    fn lose_hub(&self) {
        fs::remove_file(self.home.join("settings.json")).expect("remove the settings");
    }

    fn web(&self) -> PathBuf {
        self.home.join("web")
    }

    fn pid_file(&self) -> PathBuf {
        self.home.join("ui.pid")
    }

    fn run(&self, line: &[&str]) -> Answer {
        let mut command = Command::new(&self.program);
        command
            .arg("ui")
            .args(line)
            .current_dir(&self.home)
            .env_clear()
            .env("GOBBY_HOME", &self.home)
            .env("GOBBY_NATIVE_BIN_DIR", self.home.join("bin"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.home.join("bin").display()),
            )
            .stdin(Stdio::null());
        if self.protected {
            command.env("GOBBY_TEST_PROTECT", "1");
        }
        let output = command.output().expect("run gobby ui");
        Answer {
            exit: output.status.code().expect("normal exit"),
            stdout: String::from_utf8(output.stdout).expect("UTF-8 stdout"),
            stderr: String::from_utf8(output.stderr).expect("UTF-8 stderr"),
        }
    }

    /// What the stand-ins were asked since the last call, without the settings reads.
    fn calls(&self) -> Vec<String> {
        let path = self.home.join("calls");
        let calls = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(path);
        calls
            .lines()
            .filter(|call| *call != "gdaemon ui settings")
            .map(str::to_owned)
            .collect()
    }
}

/// Ends the stand-in server that a failed assertion left running, and its `sleep`.
impl Drop for Machine {
    fn drop(&mut self) {
        let record = fs::read(self.pid_file()).unwrap_or_default();
        let record: Value = serde_json::from_slice(&record).unwrap_or_default();
        let Some(pid) = record["pid"].as_i64().filter(|pid| *pid > 1) else {
            return;
        };
        let listed = Command::new("/bin/ps")
            .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
            .output();
        // Only this home's `npm` runs from this home; any other process keeps running.
        let npm = self.home.join("bin/npm");
        let is_ours = listed.is_ok_and(|listed| {
            String::from_utf8_lossy(&listed.stdout).contains(&*npm.to_string_lossy())
        });
        if is_ours {
            // The server leads its own process group.
            let _ = Command::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .status();
        }
    }
}

/// A process that is no web UI server, ended with the test.
struct Stranger(Child);

impl Stranger {
    fn start(folder: &Path) -> Self {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .current_dir(folder)
            .spawn()
            .expect("start sleep");
        Self(child)
    }

    fn is_running(&mut self) -> bool {
        self.0.try_wait().expect("look at sleep").is_none()
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn recordings_replay() {
    let disabled = json!({"enabled": false});
    let production = json!({"mode": "production"});
    for (name, settings) in [
        ("build_no_web_dir", json!({})),
        ("build_unknown_option", json!({})),
        ("dev_no_web_dir", json!({})),
        ("expose_bad_port", json!({})),
        ("install_deps_no_web_dir", json!({})),
        ("restart_disabled", disabled.clone()),
        ("restart_production", production.clone()),
        ("start_disabled", disabled.clone()),
        ("start_production", production.clone()),
        ("status_disabled", disabled),
        ("status_production", production),
        ("status_unknown_option", json!({})),
        ("stop_not_running", json!({})),
        ("stop_unknown_option", json!({})),
    ] {
        let golden = CliGolden::load(&format!("cli_v1b_ui_{name}")).expect(name);
        let mut machine = Machine::new(settings);
        machine.protected = true;
        let line: Vec<&str> = golden.invocation.argv.iter().map(String::as_str).collect();
        let answer = machine.run(&line[1..]);
        let stdout = golden.response.stdout.replace("@port:daemon@", "61001");
        assert_eq!(
            (answer.exit, answer.stdout, answer.stderr),
            (golden.response.exit, stdout, golden.response.stderr),
            "{name}"
        );
    }
}

#[test]
fn each_verb_has_its_help() {
    let machine = Machine::new(json!({}));
    let forget = "  --forget  Forget Gobby's exposure intent without asserting Serve state was\n            removed.\n  --help    Show this message and exit.\n";
    let plain = "  --help  Show this message and exit.\n";
    for (verb, about, options) in [
        ("build", "Build the web UI for production.", plain),
        (
            "dev",
            "Start the web UI development server with hot-reload (foreground).",
            "  -p, --port INTEGER  Dev server port\n  -h, --host TEXT     Dev server host\n  --help              Show this message and exit.\n",
        ),
        (
            "expose",
            "Expose the web UI to this machine's Tailscale network and record the choice.",
            "  --port INTEGER RANGE  HTTPS port on this node that serves the tailnet-only Web\n                        UI.  [default: 443; 1<=x<=65535]\n  --help                Show this message and exit.\n",
        ),
        ("install-deps", "Install web UI dependencies.", plain),
        (
            "mcp-expose",
            "Expose only the /mcp route on this node, optionally over Funnel.",
            "  --port INTEGER RANGE  HTTPS port on this node. Tailscale Funnel allows only\n                        443, 8443 and 10000.  [default: 443; 1<=x<=65535]\n  --funnel              Publish /mcp on the public internet with Funnel. Use a\n                        key from 'gobby auth key --mint'.\n  --help                Show this message and exit.\n",
        ),
        (
            "mcp-unexpose",
            "Remove Gobby's recorded /mcp Tailscale handler.",
            forget,
        ),
        ("restart", "Restart the web UI server.", plain),
        ("start", "Start the web UI server.", plain),
        ("status", "Show web UI server status.", plain),
        ("stop", "Stop the web UI server.", plain),
        (
            "unexpose",
            "Remove Gobby's recorded Web UI Tailscale handler.",
            forget,
        ),
    ] {
        let help =
            format!("Usage: gobby ui {verb} [OPTIONS]\n\n  {about}\n\nOptions:\n{options}");
        machine.run(&[verb, "--help"]).is(0, &help, "");
    }
    assert!(machine.calls().is_empty());
}

#[test]
fn usage_errors_match_click() {
    let machine = Machine::new(json!({}));
    let lines: [(&[&str], bool, &str); 8] = [
        (
            &["dev", "--port", "x"],
            true,
            "Invalid value for '--port' / '-p': 'x' is not a valid integer.",
        ),
        (&["dev", "-p"], false, "Option '-p' requires an argument."),
        (&["dev", "-x"], true, "No such option '-x'."),
        (
            &["expose", "--port", "65536"],
            true,
            "Invalid value for '--port': 65536 is not in the range 1<=x<=65535.",
        ),
        (&["expose", "--funnel"], true, "No such option '--funnel'."),
        (
            &["mcp-expose", "--port", "x"],
            true,
            "Invalid value for '--port': 'x' is not a valid integer range.",
        ),
        (
            &["unexpose", "--forget=1"],
            false,
            "Option '--forget' does not take a value.",
        ),
        (&["start", "x"], true, "Got unexpected extra argument (x)"),
    ];
    for (line, with_usage, error) in lines {
        let verb = line[0];
        let usage = if with_usage {
            format!("Usage: gobby ui {verb} [OPTIONS]\nTry 'gobby ui {verb} --help' for help.\n\n")
        } else {
            String::new()
        };
        machine
            .run(line)
            .is(2, "", &format!("{usage}Error: {error}\n"));
    }
    assert!(machine.calls().is_empty());
}

#[test]
fn exposure_changes_run_in_gdaemon() {
    let machine = Machine::new(json!({}));
    let lines: [(&[&str], &str); 7] = [
        (&["expose"], "expose --port 443"),
        (&["expose", "--port", "8443"], "expose --port 8443"),
        (&["unexpose"], "unexpose"),
        (&["unexpose", "--forget"], "unexpose --forget"),
        (&["mcp-expose"], "mcp-expose --port 443"),
        (
            &["mcp-expose", "--funnel", "--port=10000"],
            "mcp-expose --port 10000 --funnel",
        ),
        (&["mcp-unexpose", "--forget"], "mcp-unexpose --forget"),
    ];
    for (line, call) in lines {
        let verb = line[0];
        machine.run(line).is(
            3,
            &format!("answer of {verb}\n"),
            &format!("complaint of {verb}\n"),
        );
        assert_eq!(machine.calls(), [format!("gdaemon ui {call}")]);
    }
}

#[test]
fn a_server_is_started_shown_and_stopped() {
    let machine = Machine::with_web(json!({}));
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("free port");
        listener.local_addr().expect("address").port()
    };
    let web = machine.web();
    let settings = json!({"port": port, "web_dir": web, "previous_web_dir": web});
    machine.set(settings.clone());
    fs::write(machine.home.join("serve"), "").expect("serve");

    let started = machine.run(&["start"]);
    let record = fs::read_to_string(machine.pid_file()).expect("ui.pid");
    let record: Value = serde_json::from_str(&record).expect("ui.pid is JSON");
    let pid = record["pid"].as_u64().expect("recorded pid");
    let url = format!("http://127.0.0.1:{port}");
    started.is(
        0,
        &format!("UI dev server started (PID: {pid}) at {url}\n"),
        "",
    );
    assert_eq!(
        machine.calls(),
        [format!(
            "npm run dev -- --host 127.0.0.1 --port {port} in {} with 61001 61002",
            web.display()
        )]
    );

    machine.run(&["start"]).is(
        1,
        "",
        &format!("UI server is already running (PID: {pid})\n"),
    );
    let exposure = "Web UI exposure: off\nMCP exposure: off\n";
    machine.run(&["status"]).is(
        0,
        &format!(
            "Web UI: Enabled (mode: auto -> dev)\n  Status: Running (PID: {pid})\n  URL: {url}\n{exposure}"
        ),
        "",
    );

    let restarted = machine.run(&["restart"]);
    assert_eq!((restarted.exit, restarted.stderr.as_str()), (0, ""));
    let record = fs::read_to_string(machine.pid_file()).expect("ui.pid");
    let record: Value = serde_json::from_str(&record).expect("ui.pid is JSON");
    let next = record["pid"].as_u64().expect("recorded pid");
    assert_ne!(next, pid);
    assert_eq!(
        restarted.stdout,
        format!("UI dev server started (PID: {next}) at {url}\n")
    );

    machine.lose_hub();
    machine.run(&["stop"]).is(0, "UI server stopped\n", "");
    assert!(!machine.pid_file().exists());
    machine.set(settings);
    machine.run(&["status"]).is(
        0,
        &format!("Web UI: Enabled (mode: auto -> dev)\n  Status: Stopped\n{exposure}"),
        "",
    );
}

#[test]
fn a_start_that_cannot_serve_says_so() {
    let machine = Machine::new(json!({"mode": "dev"}));
    machine
        .run(&["start"])
        .is(1, "", "Error: Web UI directory not found\n");

    let machine = Machine::with_web(json!({}));
    let taken = TcpListener::bind("127.0.0.1:0").expect("taken port");
    let port = taken.local_addr().expect("address").port();
    machine.set(json!({"port": port, "web_dir": machine.web()}));
    machine.run(&["start"]).is(
        1,
        "",
        &format!(
            "Port {port} is in use by a non-Gobby UI process; aborting UI server spawn\n\
             Failed to start UI server\n"
        ),
    );
    assert!(machine.calls().is_empty());
    assert!(!machine.pid_file().exists());
}

#[test]
fn stop_leaves_other_processes_alone() {
    let machine = Machine::with_web(json!({}));
    machine.lose_hub();
    let mut stranger = Stranger::start(&machine.web());
    let pid = stranger.0.id();

    let record = format!(r#"{{"pid": {pid}, "started_at": null}}"#);
    fs::write(machine.pid_file(), &record).expect("ui.pid");
    machine.run(&["stop"]).is(
        1,
        "",
        &format!(
            "Refusing to stop PID {pid} from ui.pid: process identity does not match Gobby UI\n\
             Failed to stop UI server\n"
        ),
    );
    assert!(stranger.is_running());
    let kept = fs::read_to_string(machine.pid_file()).expect("ui.pid is kept");
    assert_eq!(kept, record);

    // The pid belongs to a later process than the recorded one.
    let record = format!(r#"{{"pid": {pid}, "started_at": 1.0}}"#);
    fs::write(machine.pid_file(), &record).expect("ui.pid");
    machine
        .run(&["stop"])
        .is(0, "UI server is not running\n", "");
    assert!(stranger.is_running());
    let kept = fs::read_to_string(machine.pid_file()).expect("ui.pid is kept");
    assert_eq!(kept, record);
}

#[test]
fn npm_verbs_run_in_the_web_folder() {
    let machine = Machine::with_web(json!({}));
    let web = machine.web();
    let folder = web.display();
    // Without the server's ports, which only `start` hands on.
    let call = |line: &str| format!("npm {line} in {folder} with  ");

    machine
        .run(&["install-deps"])
        .is(0, "Dependencies installed\n", "");
    assert!(machine.calls().is_empty());

    machine.run(&["build"]).is(
        0,
        &format!("Building web UI...\nnpm prints run\nBuild complete: {folder}/dist\n"),
        "",
    );
    assert_eq!(machine.calls(), [call("run build")]);

    let serving = "Press Ctrl+C to stop\n\nnpm prints run\n";
    machine.run(&["dev"]).is(
        0,
        &format!("Starting dev server at http://localhost:60889\n{serving}"),
        "",
    );
    assert_eq!(
        machine.calls(),
        [call("run dev -- --host localhost --port 60889")]
    );
    machine.run(&["dev", "-h", "::1", "-p", "61005"]).is(
        0,
        &format!("Starting dev server at http://::1:61005\n{serving}"),
        "",
    );
    assert_eq!(
        machine.calls(),
        [call("run dev -- --host ::1 --port 61005")]
    );

    fs::write(machine.home.join("exit-run"), "7").expect("exit code");
    machine
        .run(&["build"])
        .is(7, "Building web UI...\nnpm prints run\n", "Build failed\n");
    machine.run(&["dev"]).is(
        7,
        &format!("Starting dev server at http://localhost:60889\n{serving}"),
        "Dev server failed with code 7\n",
    );
}

#[test]
fn dependencies_are_installed_first() {
    let machine = Machine::with_web(json!({}));
    let web = machine.web();
    fs::remove_dir_all(web.join("node_modules")).expect("remove node_modules");
    let reason = "Installing dependencies: node_modules is missing\n";
    let install = format!("npm ci in {} with  ", web.display());

    machine.run(&["install-deps"]).is(
        0,
        &format!("{reason}npm prints ci\nDependencies installed\n"),
        "",
    );
    assert_eq!(machine.calls(), [install.clone()]);

    fs::write(machine.home.join("exit-ci"), "5").expect("exit code");
    for verb in ["install-deps", "build", "dev"] {
        machine.run(&[verb]).is(
            1,
            &format!("{reason}npm prints ci\n"),
            "Failed to install dependencies\n",
        );
        assert_eq!(machine.calls(), [install.clone()], "{verb}");
    }

    fs::remove_file(machine.home.join("bin/npm")).expect("remove npm");
    machine.run(&["install-deps"]).is(
        1,
        reason,
        "npm not found. Please install Node.js and npm.\nFailed to install dependencies\n",
    );
}
