//! The program name decides which verbs a first word can reach.
//!
//! Every verb is asked for `--help` only. A slot that a later leaf fills then prints its help
//! here instead of starting or stopping anything, and these tests need no change.

use gobby_client::command::gdaemon_exec::Gdaemon;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// Each operator verb, and the second words that another module than the group's own answers.
const OPERATOR_VERBS: [&[&str]; 33] = [
    &["comms"],
    &["config"],
    &["cron"],
    &["cutover"],
    &["datastores"],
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
    let home = root.path().join("home");
    let on_path = root.path().join("path");
    let managed = install(&home.join("bin"), "managed");
    let fallback = install(&on_path, "fallback");
    let search: Option<&OsStr> = Some(on_path.as_os_str());

    let found = Gdaemon::find(&home, search).expect("the managed binary");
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
    let found = Gdaemon::find(&home, search).expect("the binary on PATH");
    assert_eq!(found.path(), fallback);

    std::fs::remove_file(&fallback).expect("remove the binary on PATH");
    for search in [search, None] {
        let error = Gdaemon::find(&home, search).expect_err("no gdaemon is left");
        assert_eq!(error.code, 3);
        assert!(error.message.contains("gdaemon"), "{}", error.message);
    }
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
