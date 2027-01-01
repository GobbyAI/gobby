//! The program name decides which verbs a first word can reach.
//!
//! Every verb is asked for `--help` only. A slot that a later leaf fills then prints its help
//! here instead of starting or stopping anything, and these tests need no change.

use gobby_client::command::gdaemon_exec::Gdaemon;
#[cfg(unix)]
use gobby_client::command::operator_dispatch::OperatorContext;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// Each operator verb, and the second words that another module than the group's own answers.
const OPERATOR_VERBS: [&[&str]; 34] = [
    &["comms"],
    &["config"],
    &["cron"],
    &["cutover"],
    &["datastores"],
    &["files"],
    &["health"],
    &["hooks"],
    &["hub-backup"],
    &["lease"],
    &["mcp-proxy"],
    &["memory"],
    &["pack"],
    &["postgres"],
    &["postgres", "backup"],
    &["postgres", "force-revoke-run"],
    &["postgres", "install"],
    &["postgres", "repair-code-index"],
    &["postgres", "restore"],
    &["postgres", "scoped-roles"],
    &["postgres", "status"],
    &["projects"],
    &["qdrant"],
    &["restart"],
    &["rollback"],
    &["rules"],
    &["schema"],
    &["service"],
    &["sessions"],
    &["skills"],
    &["start"],
    &["status"],
    &["stop"],
    &["unpack"],
];

/// The client binary under `name`, in a home that holds no credential and no binaries.
struct Program {
    path: PathBuf,
    home: TempDir,
}

impl Program {
    fn named(name: &str) -> Self {
        let home = tempfile::tempdir().expect("temporary home");
        let path = home
            .path()
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &path).expect("copy the client");
        Self { path, home }
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(&self.path)
            .args(arguments)
            .current_dir(self.home.path())
            .env("GOBBY_HOME", self.home.path())
            .env("GOBBY_NATIVE_BIN_DIR", self.home.path().join("bin"))
            .env_remove("GOBBY_PANE_ID")
            .output()
            .expect("run the client")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(unix)]
#[test]
fn files_help_and_usage_match_python_without_running_gdaemon() {
    let gobby = Program::named("gobby");
    install(&gobby.home.path().join("bin"), "must not run");
    for recording in [
        include_str!("../../../tests/contracts/v3/cli_v5b_files_help.json"),
        include_str!("../../../tests/contracts/v3/cli_v5b_files_unknown_subcommand.json"),
        include_str!("../../../tests/contracts/v3/cli_v5b_files_migrate_unknown_option.json"),
    ] {
        let record: serde_json::Value = serde_json::from_str(recording).expect("recorded CLI");
        let argv = record["invocation"]["argv"]
            .as_array()
            .expect("recorded arguments");
        let argv: Vec<_> = argv
            .iter()
            .map(|arg| arg.as_str().expect("argument"))
            .collect();
        let output = gobby.run(&argv);
        let expected = &record["response"];
        assert_eq!(
            output.status.code().map(i64::from),
            expected["exit"].as_i64(),
            "{argv:?}"
        );
        assert_eq!(
            text(&output.stdout),
            expected["stdout"].as_str().expect("stdout"),
            "{argv:?}"
        );
        assert_eq!(
            text(&output.stderr),
            expected["stderr"].as_str().expect("stderr"),
            "{argv:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn files_migrate_delegates_to_the_local_one_shot() {
    let gobby = Program::named("gobby");
    install(&gobby.home.path().join("bin"), "dispatched");
    let output = gobby.run(&["files", "migrate"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(text(&output.stdout), "dispatched files-migrate \n");
    assert!(output.stderr.is_empty());
}

#[test]
fn the_client_name_keeps_the_workspace_verbs() {
    let program = Program::named("gclient");
    for words in OPERATOR_VERBS {
        let verb = words[0];
        let output = program.run(words);
        assert_eq!(output.status.code(), Some(2), "{words:?}");
        assert_eq!(
            text(&output.stderr),
            format!("gclient {verb}: unknown verb: {verb}\n")
        );
        assert_eq!(text(&output.stdout), "", "{words:?}");
    }
    let help = program.run(&["help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(text(&help.stdout).contains("send-keys"));
    let split = program.run(&["split", "--help"]);
    assert_eq!(split.status.code(), Some(0));
}

/// Without words both names open the workspace. No stream here is a terminal, as in a pipe or a
/// script: the workspace waits for its daemon and ends when its input does, which is at once. The
/// drawn frame is left out, because the input can end before or after it.
#[test]
fn both_names_open_the_workspace_without_arguments() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve a port");
    let url = format!("http://{}", listener.local_addr().expect("its address"));
    drop(listener);
    let run = |name: &str, pane: Option<&str>| {
        let program = Program::named(name);
        std::fs::write(
            program.home.path().join("bootstrap.yaml"),
            format!("daemon_url: '{url}'\napi_key: test-token\n"),
        )
        .expect("write the bootstrap file");
        let mut command = Command::new(&program.path);
        command
            .current_dir(program.home.path())
            .env("GOBBY_HOME", program.home.path())
            .env_remove("GOBBY_PANE_ID");
        for name in [
            "GOBBY_DAEMON_URL",
            "GOBBY_PORT",
            "GOBBY_DAEMON_PORT",
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
            gobby_core::local_token::AGENT_API_TOKEN_ENV,
        ] {
            command.env_remove(name);
        }
        if let Some(pane) = pane {
            command.env("GOBBY_PANE_ID", pane);
        }
        let output = command.output().expect("run the client");
        (output.status.code(), text(&output.stderr))
    };
    for (pane, code, reason) in [
        (None, 0, format!("daemon unreachable at {url}")),
        (
            Some("test-parent-pane"),
            1,
            "gclient cannot run as a child of another gclient process".to_owned(),
        ),
    ] {
        let gclient = run("gclient", pane);
        assert_eq!(gclient.0, Some(code), "{gclient:?}");
        assert!(gclient.1.contains(&reason), "{gclient:?}");
        assert_eq!(run("gobby", pane), gclient);
    }
}

#[test]
fn the_gobby_name_reads_operator_verbs() {
    let program = Program::named("gobby");

    let ported = program.run(&["rollback", "--help"]);
    assert_eq!(ported.status.code(), Some(0), "{}", text(&ported.stderr));
    assert!(text(&ported.stdout).starts_with("Usage: gobby rollback "));

    // `split` is a workspace verb, which the operator name does not read.
    for word in ["nosuchcommand", "split"] {
        let unknown = program.run(&[word]);
        assert_eq!(unknown.status.code(), Some(2), "{word}");
        assert_eq!(
            text(&unknown.stderr),
            format!(
                "Usage: gobby [OPTIONS] COMMAND [ARGS]...\n\
                 Try 'gobby --help' for help.\n\n\
                 Error: No such command '{word}'.\n"
            )
        );
        assert_eq!(text(&unknown.stdout), "", "{word}");
    }

    let option = program.run(&["--nosuch"]);
    assert_eq!(option.status.code(), Some(2));
    assert!(text(&option.stderr).ends_with("Error: No such option '--nosuch'.\n"));

    for words in OPERATOR_VERBS {
        let mut arguments = words.to_vec();
        arguments.push("--help");
        let output = program.run(&arguments);
        let stderr = text(&output.stderr);
        assert!(
            !stderr.contains("No such command") && !stderr.contains("unknown verb"),
            "{words:?} reaches no verb: {stderr}"
        );
        // An unfilled slot refuses; a filled one prints its help.
        let expected = if stderr.contains("is not ported yet") {
            1
        } else {
            0
        };
        assert_eq!(output.status.code(), Some(expected), "{words:?}: {stderr}");
    }
}

#[tokio::test]
async fn a_missing_gdaemon_exits_three() {
    let root = tempfile::tempdir().expect("temporary directories");
    let bin_dir = root.path().join("bin");
    let on_path = root.path().join("path");
    let managed = install(&bin_dir, "managed");
    let fallback = install(&on_path, "fallback");
    let search: Option<&OsStr> = Some(on_path.as_os_str());

    let found = Gdaemon::find(&bin_dir, search).expect("the managed binary");
    assert_eq!(found.path(), managed);
    #[cfg(unix)]
    {
        let reply = found
            .read(["status-read", "--json"], &[("SLOT_VALUE", "kept")])
            .await
            .expect("run the managed binary");
        assert_eq!(reply.exit, 7);
        assert_eq!(text(&reply.stdout), "managed status-read --json kept\n");
        let exit = found
            .run(["handoff-guard"], &[])
            .await
            .expect("run with inherited streams");
        assert_eq!(exit, 7);
    }

    std::fs::remove_file(&managed).expect("remove the managed binary");
    let found = Gdaemon::find(&bin_dir, search).expect("the binary on PATH");
    assert_eq!(found.path(), fallback);

    // The same directory under a relative name is not searched.
    #[cfg(unix)]
    {
        let relative = from_working_directory(&on_path);
        assert!(relative.join("gdaemon").is_file(), "{relative:?}");
        let error = Gdaemon::find(&bin_dir, Some(relative.as_os_str()))
            .expect_err("a relative PATH entry is skipped");
        assert_eq!(error.code, 3);
    }

    std::fs::remove_file(&fallback).expect("remove the binary on PATH");
    for search in [search, None] {
        let error = Gdaemon::find(&bin_dir, search).expect_err("no gdaemon is left");
        assert_eq!(error.code, 3);
        assert!(error.message.contains("gdaemon"), "{}", error.message);
    }
}

/// `absolute`, reached through the parents of the working directory.
#[cfg(unix)]
fn from_working_directory(absolute: &Path) -> PathBuf {
    let working = std::env::current_dir().expect("working directory");
    let root: PathBuf = working.components().skip(1).map(|_| "..").collect();
    root.join(absolute.strip_prefix("/").expect("an absolute path"))
}

/// Set for the copy of this test program that reports what its environment resolves to.
#[cfg(unix)]
const RESOLVE_GDAEMON: &str = "GOBBY_TEST_RESOLVE_GDAEMON";

/// A verb runs the `gdaemon` that a promotion replaces, wherever `GOBBY_HOME` is.
#[cfg(unix)]
#[test]
fn verbs_run_the_gdaemon_that_promotions_replace() {
    if std::env::var_os(RESOLVE_GDAEMON).is_some() {
        let context = OperatorContext::from_process().expect("operator context");
        let gdaemon = context.gdaemon().expect("a gdaemon");
        println!("resolved={}", gdaemon.path().display());
        return;
    }
    let root = tempfile::tempdir().expect("temporary directories");
    let user = root.path().join("user");
    let gobby_home = root.path().join("home");
    let override_dir = root.path().join("override");
    let on_path = root.path().join("path");
    let in_home = install(&gobby_home.join("bin"), "home");
    let overriding = install(&override_dir, "override");
    let default = install(&user.join(".gobby/bin"), "default");
    let fallback = install(&on_path, "fallback");
    let resolve = |override_dir: Option<&Path>| {
        let mut command = Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "--exact",
                "operator_dispatch::verbs_run_the_gdaemon_that_promotions_replace",
                "--nocapture",
            ])
            .env(RESOLVE_GDAEMON, "1")
            .env("HOME", &user)
            .env("GOBBY_HOME", &gobby_home)
            .env("PATH", &on_path)
            .env_remove("GOBBY_NATIVE_BIN_DIR");
        if let Some(directory) = override_dir {
            command.env("GOBBY_NATIVE_BIN_DIR", directory);
        }
        let output = command.output().expect("run the copy");
        let stdout = text(&output.stdout);
        let (_, resolved) = stdout
            .split_once("resolved=")
            .unwrap_or_else(|| panic!("nothing resolved: {stdout}{}", text(&output.stderr)));
        PathBuf::from(resolved.lines().next().expect("a path"))
    };

    assert_eq!(resolve(Some(&override_dir)), overriding);
    assert_eq!(resolve(None), default);
    std::fs::remove_file(&default).expect("remove the default binary");
    assert_eq!(resolve(None), fallback);
    assert!(in_home.is_file(), "the home's binary was there throughout");
}

/// A `gdaemon` in `directory` that prints `label`, its arguments and `SLOT_VALUE`, then exits 7.
fn install(directory: &Path, label: &str) -> PathBuf {
    std::fs::create_dir_all(directory).expect("binary directory");
    let path = directory.join(format!("gdaemon{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho \"{label} $* $SLOT_VALUE\"\nexit 7\n"),
    )
    .expect("write the fake gdaemon");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make it executable");
    }
    path
}
