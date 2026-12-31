//! `gdaemon stop-signal` against a real daemon whose worker has died. The process table, the
//! handoff lock and the signal are the shipped ones.

use std::io::Read as _;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

use anyhow::Context as _;
use clap::Parser as _;
use gobby_core::pid_file::{CheckedDaemonIdentity, read_checked_daemon};
use gobby_core::process_identity::signal_verified_unix_process;
use gobby_daemon::oneshot::stop_signal::{Options, run_admitted};
use gobby_test_support::full_daemon::{FullDaemon, pid_alive};
use serde_json::{Value, json};

use super::{admission_open, start_daemon, test_hub, wait_for};

/// Holds the identity in the copy of this test binary that runs the one-shot.
const COPY: &str = "GOBBY_FIXTURE_STOP_SIGNAL_IDENTITY";
/// Set when that copy stops the daemon for a restart.
const RESTART: &str = "GOBBY_FIXTURE_STOP_SIGNAL_RESTART";

#[derive(clap::Parser)]
struct Line {
    #[command(flatten)]
    options: Options,
}

/// The one-shot's answer and exit code for the daemon that listens at `url`.
fn stop_signal(
    home: &Path,
    url: &str,
    identity: &CheckedDaemonIdentity,
    restart: bool,
) -> anyhow::Result<(Value, Option<i32>)> {
    let mut copy = Command::new(std::env::current_exe()?);
    copy.args(["an_unavailable_daemon_gets_the_signal", "--nocapture"])
        .env(COPY, serde_json::to_string(identity)?)
        .env("GOBBY_HOME", home)
        .env("GOBBY_DAEMON_URL", url);
    if restart {
        copy.env(RESTART, "1");
    }
    let output = copy.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    // The test harness prints around the one line, and can print before it on that line.
    let answer = stdout
        .lines()
        .find_map(|line| line.find("{\"status\"").map(|start| &line[start..]))
        .with_context(|| format!("no answer: {}", String::from_utf8_lossy(&output.stderr)))?;
    Ok((serde_json::from_str(answer)?, output.status.code()))
}

#[test]
fn an_unavailable_daemon_gets_the_signal() -> anyhow::Result<()> {
    if let Ok(identity) = std::env::var(COPY) {
        let mut arguments = vec!["stop-signal", "--identity", &identity];
        if std::env::var_os(RESTART).is_some() {
            arguments.push("--restart");
        }
        let line = Line::try_parse_from(arguments)?;
        std::process::exit(run_admitted(line.options, |_| None));
    }
    let Some(_url) = test_hub() else {
        return Ok(());
    };
    let daemon = start_daemon()?;
    assert!(wait_for(|| admission_open(&daemon)), "the worker is ready");
    let home = daemon.home().join("home");
    let pid_file = home.join("gobby.pid");
    let identity = read_checked_daemon(&pid_file)?.context("the daemon holds its singleton")?;
    assert_eq!(identity.pid, daemon.daemon_pid());

    // This process owns the other listener. It gets no request, and neither one gets a signal.
    let other = TcpListener::bind(("127.0.0.1", 0))?;
    let url = format!("http://{}", other.local_addr()?);
    let received = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        other.accept()?.0.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let (answer, exit) = stop_signal(&home, &url, &identity, false)?;
    assert_eq!(answer["status"], "refused");
    let reason = answer["reason"].as_str();
    // The connection has no owner until this process accepts it.
    assert!(
        matches!(reason, Some("owner_mismatch" | "no_owner")),
        "{answer}"
    );
    assert_eq!(exit, Some(1));
    let received = received
        .join()
        .map_err(|_| anyhow::anyhow!("the other listener panicked"))??;
    assert!(received.is_empty(), "the request was sent");
    assert!(pid_alive(identity.pid), "the daemon still runs");

    signal_without_a_worker(&daemon, &identity, false)?;
    let record = last_stop(&home)?;
    assert_eq!(record["source"], "cli_stop");
    assert_eq!(record["intent"], "stop");
    daemon.teardown()?;
    Ok(())
}

#[test]
fn a_restart_is_recorded_before_an_unavailable_daemon_is_signalled() -> anyhow::Result<()> {
    let Some(_url) = test_hub() else {
        return Ok(());
    };
    let daemon = start_daemon()?;
    assert!(wait_for(|| admission_open(&daemon)), "the worker is ready");
    let home = daemon.home().join("home");
    let identity =
        read_checked_daemon(&home.join("gobby.pid"))?.context("the daemon holds its singleton")?;

    signal_without_a_worker(&daemon, &identity, true)?;
    let record = last_stop(&home)?;
    assert_eq!(record["source"], "cli_restart");
    assert_eq!(record["intent"], "restart");
    assert_eq!(record["details"]["restart_scope"], "supervisor");
    daemon.teardown()?;
    Ok(())
}

/// The last recorded stop. A stopping daemon can consume the active record, but not this one.
fn last_stop(home: &Path) -> anyhow::Result<Value> {
    let record =
        std::fs::read(home.join("shutdown_source.json")).context("no stop was recorded")?;
    Ok(serde_json::from_slice(&record)?)
}

/// Kills the worker, then has the one-shot end the daemon, which cannot stop itself.
fn signal_without_a_worker(
    daemon: &FullDaemon,
    identity: &CheckedDaemonIdentity,
    restart: bool,
) -> anyhow::Result<()> {
    let home = daemon.home().join("home");
    let worker = daemon.worker_pid().context("the worker was recorded")?;
    assert!(signal_verified_unix_process(worker, true, || true));
    assert!(
        wait_for(|| !admission_open(daemon)),
        "the daemon is unavailable"
    );
    let (answer, exit) = stop_signal(&home, &daemon.front_door(), identity, restart)?;
    assert_eq!(answer, json!({"status": "signalled"}));
    assert_eq!(exit, Some(0));
    assert!(
        read_checked_daemon(&home.join("gobby.pid"))?.is_none(),
        "the singleton is free"
    );
    Ok(())
}
