use super::{MONITORS_END, Started};
use crate::lifecycle::backend::SupervisorExit;
use serde_json::json;
use std::{
    fs,
    future::ready,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Instant,
};

const PLAIN: &str = "echo up; exec sleep 60";
const IGNORES_SIGTERM: &str =
    "trap '' TERM; echo up; i=0; while [ $i -lt 60 ]; do sleep 1; i=$((i+1)); done";

/// A stand-in monitor that has installed its SIGTERM handling when this returns.
fn monitor(script: &str) -> anyhow::Result<Child> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("piped stdout")).read_line(&mut line)?;
    anyhow::ensure!(line == "up\n", "the stand-in did not start");
    Ok(child)
}

fn tracked(script: &str) -> anyhow::Result<(Started, u32)> {
    let child = monitor(script)?;
    let pid = child.id();
    let started = Started::default();
    started.track(child);
    Ok((started, pid))
}

/// A stop's end that leaves the step its full time.
fn end() -> Instant {
    Instant::now() + MONITORS_END
}

fn runs(pid: u32) -> bool {
    // SAFETY: signal 0 only asks whether the pid exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn a_started_monitor_ends_and_one_that_ignores_sigterm_is_killed() -> anyhow::Result<()> {
    for script in [PLAIN, IGNORES_SIGTERM] {
        let (started, pid) = tracked(script)?;
        assert_eq!(started.end(end()), Vec::<u32>::new(), "{script}");
        assert!(!runs(pid), "{script}");
    }
    Ok(())
}

#[test]
fn a_monitor_another_process_started_is_not_signalled() -> anyhow::Result<()> {
    let mut other = monitor(PLAIN)?;
    let left = Started::default().end(end());
    let running = other.try_wait()?.is_none();
    other.kill()?;
    other.wait()?;
    assert!(
        left.is_empty() && running,
        "another process's monitor was ended"
    );
    Ok(())
}

#[tokio::test]
async fn only_a_stop_that_drains_the_terminals_ends_the_monitor() -> anyhow::Result<()> {
    let marker = |intent: &str| {
        let details = json!({"drain_terminals": true, "restart_scope": "supervisor"});
        json!({"intent": intent, "timestamp": 1000.0, "details": details}).to_string()
    };
    let drained = Some(SupervisorExit::StopTerminals);
    for (case, exit, text, listed, ends) in [
        ("a consumed stop marker", drained, None, true, true),
        ("a stop marker", drained, Some(marker("stop")), true, true),
        (
            "a full restart",
            drained,
            Some(marker("restart")),
            true,
            false,
        ),
        (
            "an unreadable marker",
            drained,
            Some("{".into()),
            true,
            false,
        ),
        ("runs that cannot be listed", drained, None, false, false),
        (
            "a plain stop",
            Some(SupervisorExit::Stopped),
            None,
            true,
            false,
        ),
        (
            "a worker restart",
            Some(SupervisorExit::RestartTerminals),
            None,
            true,
            false,
        ),
        ("a failed lifetime", None, None, true, false),
    ] {
        let home = tempfile::tempdir()?;
        if let Some(text) = text {
            fs::write(home.path().join("shutdown_intent_active.json"), text)?;
        }
        let (started, pid) = tracked(PLAIN)?;
        started
            .end_at_stop(exit, Some(end().into()), home.path(), ready(listed))
            .await;
        let ended = !runs(pid);
        started.end(end());
        assert_eq!(ended, ends, "{case}");
    }
    Ok(())
}
