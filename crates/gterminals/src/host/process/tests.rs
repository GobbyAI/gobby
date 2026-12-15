use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::{MissedTickBehavior, interval, timeout};

use super::super::tests::{FIXTURE_EXIT_TIMEOUT, kill_and_reap_fixture, wait_for_fixture_exit};
use super::process_is_host;

/// Copies the shell to `<dir>/gterm`, signed like the host_lifecycle fixture.
async fn named_gterm(dir: &Path) -> PathBuf {
    let binary = dir.join("gterm");
    // macOS /bin/sh launches another executable, changing the process name.
    std::fs::copy("/bin/bash", &binary).unwrap();
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&binary)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn gterm fixture signing");
        let status = wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
            .await
            .expect("wait for gterm fixture signing");
        assert!(
            status.success(),
            "gterm fixture executable must be signed before launch"
        );
    }
    binary
}

#[tokio::test]
async fn live_gterm_is_the_host() {
    let dir = TempDir::new().unwrap();
    // A copied multicall coreutils binary can dispatch by its new name.
    // A shell builtin blocks without spawning another process.
    let mut child = Command::new(named_gterm(dir.path()).await)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let observed = process_is_host(child.id().expect("spawned fixture PID")).await;
    kill_and_reap_fixture(&mut child)
        .await
        .expect("reap live gterm fixture");
    assert!(observed.unwrap(), "a live gterm process is the host");
}

#[tokio::test]
async fn gterm_stays_the_host_after_its_binary_is_replaced_and_unlinked() {
    let dir = TempDir::new().unwrap();
    let binary = named_gterm(dir.path()).await;
    let mut child = Command::new(&binary)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Promotion renames a new inode over the name; then the name goes away too.
    let staged = dir.path().join(".gterm.new");
    std::fs::copy("/bin/bash", &staged).unwrap();
    std::fs::rename(&staged, &binary).unwrap();
    std::fs::remove_file(&binary).unwrap();
    let observed = process_is_host(child.id().expect("spawned fixture PID")).await;
    kill_and_reap_fixture(&mut child)
        .await
        .expect("reap unlinked gterm fixture");
    assert!(
        observed.unwrap(),
        "a live gterm whose executable was replaced is still the host"
    );
}

#[tokio::test]
async fn reaped_gterm_is_not_the_host() {
    let dir = TempDir::new().unwrap();
    let mut child = Command::new(named_gterm(dir.path()).await)
        .args(["-c", "exit 0"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().expect("spawned fixture PID");
    wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
        .await
        .expect("wait for fixture exit and reap");
    assert!(
        !process_is_host(pid).await.unwrap(),
        "a dead pid is not the host"
    );
}

#[tokio::test]
async fn zombie_gterm_is_not_the_host() {
    let dir = TempDir::new().unwrap();
    let mut child = Command::new(named_gterm(dir.path()).await)
        .args(["-c", "exit 0"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let raw_pid = child.id().expect("spawned fixture PID");
    let pid = Pid::from_raw(i32::try_from(raw_pid).unwrap()).unwrap();
    // Observe the exit without reaping, so the identity check sees a zombie.
    let exited = timeout(FIXTURE_EXIT_TIMEOUT, async {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let mut poll = interval(Duration::from_millis(10));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            poll.tick().await;
            match waitid(WaitId::Pid(pid), options) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error),
            }
        }
    })
    .await;
    if !matches!(exited, Ok(Ok(()))) {
        kill_and_reap_fixture(&mut child)
            .await
            .expect("clean up failed zombie fixture");
    }
    exited
        .expect("gterm fixture did not exit within 10s")
        .expect("observe unreaped fixture exit");
    let observed = process_is_host(raw_pid).await;
    wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
        .await
        .expect("reap observed zombie fixture");
    assert!(!observed.unwrap(), "a zombie gterm is not the host");
}

#[tokio::test]
async fn live_process_with_another_name_is_not_the_host() {
    assert!(
        !process_is_host(std::process::id()).await.unwrap(),
        "the test binary is not named gterm"
    );
}
