//! How `gobby` parses its root options and passes its selected bootstrap to verbs.
//!
//! The expected text is the Python command's own output (Click 8.4.2) for the same words.

use std::process::{Command, Output};
use tempfile::TempDir;

const HELP: &str = include_str!("fixtures/operator_root/help.txt");
const VERSION: &str = concat!("gobby, version ", env!("CARGO_PKG_VERSION"), "\n");

/// The client under the operator name, in a home that holds only what the cases name.
struct Gobby {
    home: TempDir,
}

impl Gobby {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("temporary home");
        std::fs::copy(env!("CARGO_BIN_EXE_gclient"), program(&home)).expect("copy the client");
        std::fs::write(home.path().join("real.yaml"), "{}\n").expect("write a config file");
        std::fs::create_dir(home.path().join("folder")).expect("create a folder");
        Self { home }
    }

    fn run(&self, arguments: &[&str]) -> (i32, String, String) {
        self.run_with_env(arguments, &[])
    }

    fn run_with_env(&self, arguments: &[&str], extra: &[(&str, &str)]) -> (i32, String, String) {
        let Output {
            status,
            stdout,
            stderr,
        } = Command::new(program(&self.home))
            .args(arguments)
            .current_dir(self.home.path())
            .env_clear()
            .env("HOME", self.home.path())
            .env("GOBBY_HOME", self.home.path().join("state"))
            .env("GOBBY_NATIVE_BIN_DIR", self.home.path().join("bin"))
            // Without a terminal the workspace takes its size from this terminal type.
            .env("TERM", "xterm-256color")
            .envs(extra.iter().copied())
            .output()
            .expect("run the client");
        (
            status.code().expect("an exit code"),
            String::from_utf8(stdout).expect("UTF-8 output"),
            String::from_utf8(stderr).expect("UTF-8 errors"),
        )
    }

    #[cfg(unix)]
    fn write_bootstrap(&self, relative: &str, yaml: &str) {
        use std::os::unix::fs::OpenOptionsExt;
        use std::{fs::OpenOptions, io::Write as _};

        let path = self.home.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("fixture parent"))
            .expect("create fixture directory");
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .expect("open bootstrap fixture")
            .write_all(yaml.as_bytes())
            .expect("write bootstrap fixture");
    }

    #[cfg(unix)]
    fn claim_mock_listener(&self) -> gobby_core::pid_file::PidFileClaim {
        use gobby_core::pid_file::{claim_pid_file, Role};

        claim_pid_file(&self.home.path().join("state/gobby.pid"), Role::Daemon)
            .expect("claim fixture daemon PID file")
            .expect("fixture daemon PID file available")
    }
}

fn program(home: &TempDir) -> std::path::PathBuf {
    home.path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX))
}

fn usage(error: &str) -> String {
    format!(
        "Usage: gobby [OPTIONS] COMMAND [ARGS]...\nTry 'gobby --help' for help.\n\nError: {error}\n"
    )
}

#[test]
fn help_and_version_print_pythons_text() {
    let gobby = Gobby::new();
    // The first of the two on the line wins, and both win over the words after them and over a
    // config path that does not exist.
    for (arguments, expected) in [
        (&["--help"][..], HELP),
        (&["--help", "--version"], HELP),
        (&["--help", "nosuch"], HELP),
        (&["--config", "real.yaml", "--help"], HELP),
        (&["--config", "missing.yaml", "--help"], HELP),
        (&["--", "--help"], HELP),
        (&["--config", "real.yaml", "--", "--help"], HELP),
        (&["--version"], VERSION),
        (&["--version", "--help"], VERSION),
        (&["--version", "nosuch"], VERSION),
        (&["--config", "missing.yaml", "--version"], VERSION),
        (&["--", "--version"], VERSION),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (0, expected.to_owned(), String::new()),
            "{arguments:?}"
        );
    }
}

#[test]
fn misused_root_options_match_click() {
    let gobby = Gobby::new();
    for (arguments, error) in [
        (&["--version=1"][..], "'--version' does not take a value"),
        (&["--help=1"], "'--help' does not take a value"),
        (&["--help", "--help=1"], "'--help' does not take a value"),
        (&["--config"], "'--config' requires an argument"),
        (&["--help", "--config"], "'--config' requires an argument"),
        (&["--", "--config"], "'--config' requires an argument"),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), format!("Error: Option {error}.\n")),
            "{arguments:?}"
        );
    }
    for (arguments, error) in [
        (&["--nosuch"][..], "No such option '--nosuch'."),
        (&["--nosuch=1"], "No such option '--nosuch'."),
        (&["--nosuch", "--help"], "No such option '--nosuch'."),
        (&["--version", "--nosuch"], "No such option '--nosuch'."),
        (&["--", "--nosuch"], "No such option '--nosuch'."),
        (
            &["--conf", "real.yaml"],
            "No such option '--conf'. Did you mean '--config'?",
        ),
        (&["--he"], "No such option '--he'. Did you mean '--help'?"),
        (
            &["--ver"],
            "No such option '--ver'. Did you mean '--version'?",
        ),
        (&["-h"], "No such option '-h'."),
        (&["-xy"], "No such option '-x'."),
        (&["-x=1"], "No such option '-x'."),
        (&["-config"], "No such option '-c'."),
        (&["--", "-x"], "No such option '-x'."),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage(error)),
            "{arguments:?}"
        );
    }
}

#[test]
fn the_config_path_must_exist() {
    let gobby = Gobby::new();
    for (arguments, shown) in [
        (&["--config", "missing.yaml"][..], "'missing.yaml'"),
        (&["--config=missing.yaml"], "'missing.yaml'"),
        (&["--config="], "''"),
        (&["--config", "--help"], "'--help'"),
        (&["--config", "real.yaml/x"], "'real.yaml/x'"),
        (&["--config", "it's.yaml"], "\"it's.yaml\""),
        (&["--config", "tab\there.yaml"], "'tab\\there.yaml'"),
        (&["--", "--config", "missing.yaml"], "'missing.yaml'"),
        // The last one counts.
        (
            &[
                "--config",
                "real.yaml",
                "--config",
                "missing.yaml",
                "nosuch",
            ],
            "'missing.yaml'",
        ),
    ] {
        let error = format!("Invalid value for '--config': Path {shown} does not exist.");
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage(&error)),
            "{arguments:?}"
        );
    }
    assert_eq!(
        gobby.run(&["--"]),
        (2, String::new(), usage("Missing command."))
    );
}

/// The workspace has no terminal here. It reports the daemon that it cannot reach and ends, so
/// its errors show which file named the address and which file it asked for the key.
#[cfg(unix)]
#[test]
fn a_config_without_a_command_opens_the_workspace_with_that_file() {
    let gobby = Gobby::new();
    // Both ports are reserved together, so they differ, and then refuse connections.
    let urls = [(); 2]
        .map(|()| std::net::TcpListener::bind("127.0.0.1:0").expect("reserve a port"))
        .map(|listener| format!("http://{}", listener.local_addr().expect("its address")));
    let [default, selected] = &urls;
    gobby.write_bootstrap(
        "state/bootstrap.yaml",
        &format!("daemon_url: '{default}'\napi_key: default-token\n"),
    );
    gobby.write_bootstrap(
        "selection.yaml",
        &format!("daemon_url: '{selected}'\napi_key: selected-token\n"),
    );

    let (exit, _, stderr) = gobby.run(&[]);
    assert_eq!(exit, 0, "{stderr}");
    let unreachable = format!("daemon unreachable at {default}");
    assert!(stderr.contains(&unreachable), "{stderr}");
    for arguments in [
        &["--config", "selection.yaml"][..],
        &["--config=selection.yaml"],
        &["--config", "real.yaml", "--config", "selection.yaml"],
        &["--config", "selection.yaml", "--"],
    ] {
        let (exit, _, stderr) = gobby.run(arguments);
        assert_eq!(exit, 0, "{arguments:?}: {stderr}");
        let unreachable = format!("daemon unreachable at {selected}");
        assert!(stderr.contains(&unreachable), "{arguments:?}: {stderr}");
        assert!(!stderr.contains(default), "{arguments:?}: {stderr}");

        let (exit, _, stderr) = gobby.run_with_env(arguments, &[("GOBBY_PANE_ID", "test-pane")]);
        assert_eq!(exit, 1, "{arguments:?}: {stderr}");
        let nested = "gclient cannot run as a child of another gclient process";
        assert!(stderr.contains(nested), "{arguments:?}: {stderr}");
    }

    gobby.write_bootstrap("broken.yaml", "api_key: [private-words\n");
    // A selected file without a key never falls back to the default file's key.
    for (arguments, reason, file) in [
        (
            &["--config", "real.yaml"][..],
            "failed to read daemon token",
            "real.yaml",
        ),
        (
            &["--config=real.yaml"],
            "failed to read daemon token",
            "real.yaml",
        ),
        (
            &["--config", "real.yaml", "--"],
            "failed to read daemon token",
            "real.yaml",
        ),
        (
            &["--config", "folder"],
            "cannot read selected bootstrap",
            "folder",
        ),
        (
            &["--config", "broken.yaml"],
            "selected bootstrap is not valid YAML",
            "broken.yaml",
        ),
    ] {
        let (exit, stdout, stderr) = gobby.run(arguments);
        assert_eq!((exit, stdout.as_str()), (1, ""), "{arguments:?}: {stderr}");
        assert!(stderr.contains(reason), "{arguments:?}: {stderr}");
        assert!(stderr.contains(file), "{arguments:?}: {stderr}");
        assert!(!stderr.contains("private-words"), "{arguments:?}: {stderr}");
    }
}

#[test]
fn an_unknown_command_gets_clicks_suggestion() {
    let gobby = Gobby::new();
    for (arguments, error) in [
        (&["nosuch"][..], "No such command 'nosuch'."),
        (&["nosuch", "--help"], "No such command 'nosuch'."),
        (&["", "--help"], "No such command ''."),
        (&["-"], "No such command '-'."),
        (&["--", "-"], "No such command '-'."),
        (&["--", "--"], "No such command '--'."),
        (&["--", "nosuch"], "No such command 'nosuch'."),
        (
            &["--config", "real.yaml", "nosuch"],
            "No such command 'nosuch'.",
        ),
        // Click parses these words again, and then still looks for a command of that name.
        (
            &["--", "--config", "real.yaml", "nosuch"],
            "No such command '--config'.",
        ),
        (&["it's"], "No such command \"it's\"."),
        (
            &["agent"],
            "No such command 'agent'. Did you mean 'agents'?",
        ),
        (
            &["statu"],
            "No such command 'statu'. (Did you mean one of: 'restart', 'start', 'status'?)",
        ),
        (
            &["plan-s"],
            "No such command 'plan-s'. (Did you mean one of: 'panes', 'plan', 'plans'?)",
        ),
    ] {
        assert_eq!(
            gobby.run(arguments),
            (2, String::new(), usage(error)),
            "{arguments:?}"
        );
    }
}

/// A command that the help lists never answers `No such command`.
#[test]
fn a_listed_command_without_a_native_verb_says_so() {
    let gobby = Gobby::new();
    assert_eq!(
        gobby.run(&["pipelines", "list"]),
        (
            1,
            String::new(),
            "Error: gobby pipelines is not ported yet.\n".to_owned()
        )
    );
}

#[test]
fn root_config_reaches_status_lease_and_agents() {
    let gobby = Gobby::new();
    for command in ["status", "lease"] {
        let (exit, stdout, stderr) = gobby.run(&["--config", "real.yaml", command, "--help"]);
        assert_eq!((exit, stderr.as_str()), (0, ""), "{command}: {stderr}");
        assert!(
            stdout.starts_with(&format!("Usage: gobby {command} ")),
            "{stdout}"
        );
    }
    let (exit, stdout, stderr) = gobby.run(&["--config", "real.yaml", "agents"]);
    assert_eq!((exit, stdout.as_str()), (2, ""), "{stderr}");
    assert!(stderr.starts_with("Usage: gobby agents "), "{stderr}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_config_routes_health_to_the_selected_daemon() {
    use crate::mock_daemon::MockDaemon;
    use serde_json::json;

    let gobby = Gobby::new();
    let default = MockDaemon::start("").await;
    let selected = MockDaemon::start("").await;
    for daemon in [&default, &selected] {
        daemon.allow_anonymous_health();
    }
    gobby.write_bootstrap(
        "state/bootstrap.yaml",
        &format!("daemon_url: {}\n", default.url()),
    );
    gobby.write_bootstrap(
        "state/selection.yaml",
        &format!("daemon_url: {}\n", selected.url()),
    );
    let _claim = gobby.claim_mock_listener();
    default.enqueue("GET", "/api/health", 200, json!({"status": "degraded"}));
    selected.enqueue("GET", "/api/health", 200, json!({"status": "ok"}));

    assert_eq!(
        gobby.run(&["health"]),
        (1, "Gobby daemon: degraded\n".into(), String::new())
    );
    assert_eq!(
        gobby.run(&["--config=state/selection.yaml", "health"]),
        (
            0,
            "Gobby daemon: healthy (daemon API)\n".into(),
            String::new()
        )
    );
    assert_eq!(default.http_request_count(), 1);
    assert_eq!(selected.http_request_count(), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_config_preserves_endpoint_override_precedence() {
    use crate::mock_daemon::MockDaemon;
    use serde_json::json;

    let gobby = Gobby::new();
    let daemon = MockDaemon::start("").await;
    daemon.allow_anonymous_health();
    daemon.enqueue("GET", "/api/health", 200, json!({"status": "ok"}));
    gobby.write_bootstrap(
        "state/bootstrap.yaml",
        &format!("daemon_url: {}\n", daemon.url()),
    );
    gobby.write_bootstrap("invalid.yaml", "daemon_url: [invalid]\n");
    let _claim = gobby.claim_mock_listener();
    let args = ["--config", "invalid.yaml", "health"];

    assert_eq!(
        gobby.run_with_env(&args, &[("GOBBY_DAEMON_URL", daemon.url())]),
        (
            0,
            "Gobby daemon: healthy (daemon API)\n".into(),
            String::new()
        )
    );
    assert_eq!(daemon.http_request_count(), 1);
    let (exit, stdout, stderr) = gobby.run(&args);
    assert_eq!(exit, 1);
    assert!(stdout.is_empty());
    assert!(stderr.contains("daemon_url"), "{stderr}");
    assert_eq!(daemon.http_request_count(), 1);
    assert_eq!(
        gobby.run(&["--config", "missing.yaml", "health"]),
        (
            2,
            String::new(),
            usage("Invalid value for '--config': Path 'missing.yaml' does not exist.")
        )
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_config_routes_operator_reads() {
    use crate::mock_daemon::MockDaemon;

    let gobby = Gobby::new();
    let default = MockDaemon::start("").await;
    let selected = MockDaemon::start("").await;
    gobby.write_bootstrap(
        "state/bootstrap.yaml",
        &format!("daemon_url: {}\n", default.url()),
    );
    gobby.write_bootstrap(
        "selection.yaml",
        &format!("daemon_url: {}\n", selected.url()),
    );
    let _claim = gobby.claim_mock_listener();

    // The local fixtures return 401 without a credential. The response must stay the same
    // when changing only the bootstrap path, and each invocation must reach its own listener.
    for arguments in [
        &["projects", "list"][..],
        &["memory", "stats"],
        &["sessions", "list"],
        &["skills", "search", "sample"],
        &["mcp-proxy", "status"],
        &["hooks", "test", "PreToolUse"],
        &["agents", "status", "#1"],
    ] {
        let counts = (default.http_request_count(), selected.http_request_count());
        let default_output = gobby.run(arguments);
        assert_eq!(default.http_request_count(), counts.0 + 1, "{arguments:?}");
        assert_eq!(selected.http_request_count(), counts.1, "{arguments:?}");

        let mut with_config = vec!["--config", "selection.yaml"];
        with_config.extend_from_slice(arguments);
        assert_eq!(gobby.run(&with_config), default_output, "{arguments:?}");
        assert_eq!(default.http_request_count(), counts.0 + 1, "{arguments:?}");
        assert_eq!(selected.http_request_count(), counts.1 + 1, "{arguments:?}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_config_controls_the_workspace_node_guard() {
    use crate::mock_daemon::MockDaemon;

    let gobby = Gobby::new();
    let daemon = MockDaemon::start("").await;
    gobby.write_bootstrap(
        "state/bootstrap.yaml",
        &serde_json::json!({
            "datastore_mode": "local",
            "daemon_url": daemon.url(),
            "files_home": gobby.home.path().join("files"),
        })
        .to_string(),
    );
    gobby.write_bootstrap(
        "selection.yaml",
        &format!(
            "datastore_mode: remote\nhub_daemon_url: https://hub.invalid\ndaemon_url: {}\n",
            daemon.url()
        ),
    );
    let _claim = gobby.claim_mock_listener();

    let (_, _, stderr) = gobby.run(&["workspaces", "list"]);
    let default_requests = daemon.http_request_count();
    assert!(default_requests > 0, "{stderr}");

    let (exit, _, stderr) = gobby.run(&["--config", "selection.yaml", "workspaces", "list"]);
    assert_eq!(exit, 1, "{stderr}");
    assert!(
        stderr.contains("workspace and pane verbs do not run on a node"),
        "{stderr}"
    );
    assert_eq!(daemon.http_request_count(), default_requests);
}

#[cfg(unix)]
#[test]
fn root_config_reaches_the_stdio_mcp_server() {
    use std::os::unix::fs::PermissionsExt;

    let gobby = Gobby::new();
    gobby.write_bootstrap("state/bootstrap.yaml", "daemon_port: 12345\n");
    gobby.write_bootstrap("state/selected config.yaml", "daemon_port: 23456\n");
    let bin = gobby.home.path().join("state/bin");
    std::fs::create_dir(&bin).expect("create fixture bin directory");
    let helper = bin.join("gmcp");
    std::fs::write(
        &helper,
        "#!/bin/sh\n\
         [ \"$#\" -eq 1 ] && [ \"$1\" = --fixture ] || exit 97\n\
         /bin/cat \"${GOBBY_BOOTSTRAP_PATH:-$GOBBY_HOME/bootstrap.yaml}\"\n",
    )
    .expect("write the stdio fixture");
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700))
        .expect("make the stdio fixture executable");

    assert_eq!(
        gobby.run(&["mcp-server", "--fixture"]),
        (0, "daemon_port: 12345\n".into(), String::new())
    );
    assert_eq!(
        gobby.run(&[
            "--config",
            "state/selected config.yaml",
            "mcp-server",
            "--fixture"
        ]),
        (0, "daemon_port: 23456\n".into(), String::new())
    );
}

#[cfg(unix)]
#[test]
fn root_config_reaches_read_only_daemon_children() {
    use std::os::unix::fs::PermissionsExt;

    let gobby = Gobby::new();
    gobby.write_bootstrap("state/bootstrap.yaml", "daemon_port: 12345\n");
    gobby.write_bootstrap("selection.yaml", "daemon_port: 23456\n");
    let bin = gobby.home.path().join("bin");
    std::fs::create_dir(&bin).expect("create fixture bin directory");
    let daemon = bin.join("gdaemon");
    std::fs::write(
        &daemon,
        "#!/bin/sh\n\
         [ \"$#\" -eq 1 ] || exit 97\n\
         [ \"$GOBBY_HOME/../bin/gdaemon\" -ef \"$0\" ] || exit 98\n\
         bootstrap=${GOBBY_BOOTSTRAP_PATH:-$GOBBY_HOME/bootstrap.yaml}\n\
         case \"$1\" in\n\
           embeddings-doctor) /bin/cat \"$bootstrap\" ;;\n\
           status-read)\n\
             if /usr/bin/grep -qx 'daemon_port: 23456' \"$bootstrap\"; then\n\
               printf '%s\\n' '{\"postgres\":{\"healthy\":true},\"qdrant\":{\"healthy\":true}}'\n\
             else\n\
               printf '%s\\n' '{\"postgres\":{\"healthy\":false},\"qdrant\":{\"healthy\":false}}'\n\
             fi ;;\n\
           *) exit 97 ;;\n\
         esac\n",
    )
    .expect("write the read-only one-shot fixture");
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o700))
        .expect("make the one-shot fixture executable");

    assert_eq!(
        gobby.run(&["embeddings", "doctor"]),
        (0, "daemon_port: 12345\n".into(), String::new())
    );
    assert_eq!(
        gobby.run(&["--config", "selection.yaml", "embeddings", "doctor"]),
        (0, "daemon_port: 23456\n".into(), String::new())
    );
    for (verb, label) in [("postgres", "Healthy:     "), ("qdrant", "Healthy:   ")] {
        let (exit, stdout, stderr) = gobby.run(&[verb, "status"]);
        assert_eq!((exit, stderr.as_str()), (0, ""), "{verb}: {stderr}");
        assert!(stdout.contains(&format!("{label}no\n")), "{stdout}");
        let (exit, stdout, stderr) = gobby.run(&["--config", "selection.yaml", verb, "status"]);
        assert_eq!((exit, stderr.as_str()), (0, ""), "{verb}: {stderr}");
        assert!(stdout.contains(&format!("{label}yes\n")), "{stdout}");
    }
}

#[cfg(unix)]
#[test]
fn root_config_reaches_install_settings_before_writing_hooks() {
    use std::os::unix::fs::PermissionsExt;

    let gobby = Gobby::new();
    gobby.write_bootstrap("state/bootstrap.yaml", "daemon_port: 12345\n");
    gobby.write_bootstrap("state/selection.yaml", "daemon_port: 23456\n");
    let bin = gobby.home.path().join("state/bin");
    std::fs::create_dir(&bin).expect("create the managed fixture bin directory");
    let daemon = bin.join("gdaemon");
    std::fs::write(
        &daemon,
        "#!/bin/sh\n\
         [ \"$#\" -eq 1 ] && [ \"$1\" = provider-hook-settings ] || exit 97\n\
         IFS= read -r line < \"${GOBBY_BOOTSTRAP_PATH:-$GOBBY_HOME/bootstrap.yaml}\" || exit 98\n\
         printf '%s\\n' \"$line\" > \"$GOBBY_HOME/provider-hook-settings-read\"\n\
         exit 1\n",
    )
    .expect("write the refusing one-shot fixture");
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o700))
        .expect("make the one-shot fixture executable");
    let env = [("GOBBY_NATIVE_BIN_DIR", bin.to_str().expect("fixture path"))];
    let selection = gobby.home.path().join("state/provider-hook-settings-read");

    for (args, port) in [
        (&["install", "codex", "--no-interactive"][..], 12345),
        (
            &[
                "--config",
                "state/selection.yaml",
                "install",
                "codex",
                "--no-interactive",
            ],
            23456,
        ),
    ] {
        let (exit, stdout, stderr) = gobby.run_with_env(args, &env);
        assert_eq!((exit, stdout.as_str()), (1, ""), "{args:?}");
        assert_eq!(stderr, "Error: Could not load provider hook settings.\n");
        assert_eq!(
            std::fs::read_to_string(&selection).expect("child read the selected bootstrap"),
            format!("daemon_port: {port}\n"),
        );
    }
    assert!(!gobby.home.path().join(".codex").exists());
}
