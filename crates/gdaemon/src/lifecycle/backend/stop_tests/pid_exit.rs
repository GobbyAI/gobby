//! A stop that ends the lifetime removes the gobby.pid that names this process, as Python's exit
//! cleanup does, so a later process that reuses the PID is not taken for a live daemon. The
//! lock file stays.

use super::*;
use crate::lifecycle::pid_file::{ProbeState, probe_daemon_lock};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committed_stop_removes_the_pid_file_that_names_this_process() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let pid_file = home.join("gobby.pid");
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, named) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let named = std::fs::read_to_string(&pid_file).ok();
            commit(&control, http_stop());
            assert!(
                life.wait(SPAWN_WAIT, || life.exited()).await,
                "the committed stop ends the lifetime"
            );
            named
        })
        .await;
    assert_eq!(
        exit.expect("the lifetime ends cleanly"),
        SupervisorExit::Stopped
    );
    assert_eq!(
        named,
        Some(std::process::id().to_string()),
        "the machine claim wrote this process's PID"
    );
    assert!(
        !pid_file.exists(),
        "the stop removed the gobby.pid that names this process"
    );
    assert!(home.join("gobby.pid.lock").exists(), "the lock file stays");
    assert_eq!(
        probe_daemon_lock(&pid_file).expect("the lock is readable"),
        ProbeState::Absent
    );
}
