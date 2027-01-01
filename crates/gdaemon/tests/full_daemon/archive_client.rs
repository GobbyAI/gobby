//! `gclient unpack` around a real daemon: it stops the daemon, restores, and starts a new one.
//!
//! gclient's side is `command::pack::tests::client_fixture` in its own test binary. Both public
//! verbs are still held, so a wrapper in a private bin folder stands in for the installed gdaemon.
//! It answers the start proof and the managed-services start itself, so no Docker command runs.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;
use gobby_core::pid_file::{CheckedDaemonIdentity, ProcessPresence, read_checked_daemon};
use gobby_core::process_identity::signal_verified_unix_process;
use gobby_test_support::http_sender::agent;
use serde_json::json;

use super::{GDAEMON, SEED_PATH, admission_open, start_daemon, test_hub, wait_for};

/// The built test binary of gobby-client's library.
const CLIENT: &str = "GOBBY_TEST_CLIENT_BINARY";
const CLIENT_ROW: &str = "command::pack::tests::client_fixture::archive_client_fixture";

/// What the harness gives its own daemon and the client's start does not pass on. The wrapper
/// gets each value under a `FIXTURE_` name and sets the real name for `serve` only.
const SERVE_ENVIRONMENT: [&str; 9] = [
    "GOBBY_BACKEND_COMMAND",
    "PATH",
    "PYTHONPATH",
    "DATABASE_URL",
    "GOBBY_E2E_OWNER_PID",
    "GOBBY_E2E_OWNER_CREATE_TIME",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
];

/// Every call is recorded. A call that the row does not expect fails and leaves `unexpected`.
/// `ps` prints `Z` for the original until the harness, its parent, reaps it.
/// `serve` uses `export`, because `env NAME=value` would show the values as process arguments.
const WRAPPER: &str = r#"#!/bin/sh
bin=${0%/*}
printf '%s\n' "$1" >> "$bin/commands"
case "$1" in
    start-proof) exit 0 ;;
    managed-services) [ "$2" = start ] && exit 0 ;;
    handoff-guard|status-read)
        exec /usr/bin/env GOBBY_NATIVE_BIN_DIR="$FIXTURE_NATIVE_BIN" "$FIXTURE_NATIVE_BIN/gdaemon" "$@" ;;
    serve)
        export GOBBY_NATIVE_BIN_DIR="$FIXTURE_NATIVE_BIN"
        export GOBBY_BACKEND_COMMAND="${FIXTURE_GOBBY_BACKEND_COMMAND?}"
        export PATH="${FIXTURE_PATH?}"
        export PYTHONPATH="${FIXTURE_PYTHONPATH?}"
        export DATABASE_URL="${FIXTURE_DATABASE_URL?}"
        export GOBBY_E2E_OWNER_PID="${FIXTURE_GOBBY_E2E_OWNER_PID?}"
        export GOBBY_E2E_OWNER_CREATE_TIME="${FIXTURE_GOBBY_E2E_OWNER_CREATE_TIME?}"
        export ANTHROPIC_API_KEY="${FIXTURE_ANTHROPIC_API_KEY?}"
        export OPENAI_API_KEY="${FIXTURE_OPENAI_API_KEY?}"
        export GEMINI_API_KEY="${FIXTURE_GEMINI_API_KEY?}"
        exec "$FIXTURE_NATIVE_BIN/gdaemon" "$@" ;;
    unpack)
        case " $* " in
            *' --dry-run '*) ;;
            *) /bin/ps -o stat= -p "$FIXTURE_ORIGINAL_PID" > "$bin/original-state" ;;
        esac
        words=
        for word in "$@"; do words="$words,\"$word\""; done
        export GOBBY_TEST_PACK_ARGV_FIXTURE="[${words#,}]"
        exec "$FIXTURE_SUITE" --exact --nocapture --quiet oneshot_pack::one_shot_fixture ;;
esac
printf '%s\n' "$*" >> "$bin/unexpected"
printf 'unexpected fixture child operation\n' >&2
exit 99
"#;

/// Ends the daemon that the client started. The harness knows only the one it started itself.
struct Replacement {
    pid_file: PathBuf,
    original: CheckedDaemonIdentity,
}

impl Replacement {
    fn identity(&self) -> Option<CheckedDaemonIdentity> {
        read_checked_daemon(&self.pid_file)
            .ok()
            .flatten()
            .filter(|current| *current != self.original)
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        let Some(identity) = self.identity() else {
            return;
        };
        for force in [false, true] {
            signal_verified_unix_process(identity.pid, force, || {
                identity.presence() == ProcessPresence::Same
            });
            if wait_for(|| identity.presence() == ProcessPresence::Gone) {
                return;
            }
        }
    }
}

fn summary_archive(root: &Path) -> anyhow::Result<PathBuf> {
    let source = root.join("archive-source");
    let summaries = source.join("gobby/session_summaries");
    fs::create_dir_all(&summaries)?;
    fs::write(summaries.join("witness.md"), "archived summary\n")?;
    let archive = root.join("client-fixture.tar.gz");
    let status = Command::new("/usr/bin/tar")
        .args(["--format", "ustar", "-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(&source)
        .arg("gobby/session_summaries/witness.md")
        .env("COPYFILE_DISABLE", "1")
        .status()?;
    anyhow::ensure!(status.success(), "the fixture archive was not written");
    Ok(archive)
}

#[test]
#[ignore = "needs GOBBY_TEST_CLIENT_BINARY, the built test binary of gobby-client's library"]
fn unpack_replaces_a_running_daemon() -> anyhow::Result<()> {
    // test-quality: allow UNCONDITIONAL_SKIP -- needs another crate's test binary, so it is selected explicitly
    let client = PathBuf::from(std::env::var_os(CLIENT).with_context(|| format!("set {CLIENT}"))?);
    let client = client.canonicalize()?;
    test_hub().context("the row needs the isolated test hub")?;
    // The harness refuses the live hub, and chooses a free port and a home in a temporary folder.
    let daemon = start_daemon()?;
    assert!(wait_for(|| admission_open(&daemon)), "the daemon is ready");
    let root = daemon.home().canonicalize()?;
    let home = root.join("home");
    let pid_file = home.join("gobby.pid");
    let original = read_checked_daemon(&pid_file)?.context("the daemon holds its singleton")?;
    assert_eq!(original.pid, daemon.daemon_pid());

    // The restore refuses a home that others can read. The harness leaves its home at the umask.
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    let bin = root.join("client-bin");
    let operator = root.join("operator/.gobby");
    fs::create_dir(&bin)?;
    fs::create_dir_all(&operator)?;
    fs::write(operator.join("bootstrap.yaml"), "{}\n")?;
    fs::write(bin.join("gdaemon"), WRAPPER)?;
    fs::set_permissions(bin.join("gdaemon"), fs::Permissions::from_mode(0o755))?;
    let archive = summary_archive(&root)?;
    let native = Path::new(GDAEMON)
        .parent()
        .context("gdaemon has a folder")?;

    let replacement = Replacement {
        pid_file,
        original: original.clone(),
    };
    let mut command = Command::new(client);
    command
        .args(["--exact", "--nocapture", "--quiet", CLIENT_ROW])
        .current_dir(root.join("project"))
        .env_clear()
        .env("PATH", SEED_PATH)
        .env("HOME", &home)
        .env("GOBBY_HOME", &home)
        .env("GOBBY_CONFIG", home.join("config.yaml"))
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_ALLOW_WORKTREE_DAEMON", "1")
        .env("GOBBY_NATIVE_BIN_DIR", &bin)
        .env("GOBBY_TEST_ARCHIVE_CLIENT_ROOT", &root)
        .env(
            "GOBBY_TEST_ARCHIVE_CLIENT_ARGV",
            json!([archive, "--no-postgres", "--no-docker"]).to_string(),
        )
        .env("GOBBY_TEST_PACK_ACCOUNT_FIXTURE", root.join("operator"))
        .env("FIXTURE_NATIVE_BIN", native)
        .env("FIXTURE_SUITE", std::env::current_exe()?)
        .env("FIXTURE_ORIGINAL_PID", original.pid.to_string());
    for name in SERVE_ENVIRONMENT {
        let value = daemon
            .launch_variable(name)
            .with_context(|| format!("the harness launch has no {name}"))?;
        command.env(format!("FIXTURE_{name}"), value);
    }
    if let Some(folder) = std::env::var_os("TMPDIR") {
        command.env("TMPDIR", folder);
    }
    let output = command.output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{text}");

    let calls = fs::read_to_string(bin.join("commands"))?;
    assert!(!bin.join("unexpected").exists(), "unexpected call: {calls}");
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(calls.lines().any(|call| call == "managed-services"));
    let state = fs::read_to_string(bin.join("original-state"))?;
    assert!(
        state.trim().is_empty() || state.trim().starts_with('Z'),
        "the original daemon still ran when the restore began: {state}"
    );
    assert_eq!(
        fs::read_to_string(home.join("session_summaries/witness.md"))?,
        "archived summary\n"
    );

    let restarted = replacement
        .identity()
        .context("no new daemon holds the singleton")?;
    assert_eq!(original.presence(), ProcessPresence::Gone);
    assert_eq!(restarted.presence(), ProcessPresence::Same);
    // Like Python's, the client's start ends with the startup progress. Admission opens after it.
    let opened = wait_for(|| admission_open(&daemon));
    let response = agent()
        .get(&format!("{}/api/auth/status", daemon.front_door()))
        .call()
        .or_else(|error| {
            error
                .into_response()
                .context("the new daemon did not answer")
        })?;
    let status = response.status();
    let body = response.into_string()?;
    assert!(opened, "the new daemon stayed closed: {status} {body}");
    assert_eq!(status, 200, "the new daemon serves the same port: {body}");

    drop(replacement);
    assert_eq!(restarted.presence(), ProcessPresence::Gone);
    daemon.teardown()?;
    Ok(())
}
