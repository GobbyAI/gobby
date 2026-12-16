use std::process::Command;

use super::exit_observed;

#[test]
fn one_shot_refuses_a_replaced_held_working_directory() {
    use std::fs::{self, File};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::child::{
        Capture, ChildError, ChildSpec, LeaderExit, RunOutcome, RunSpec, run_blocking,
    };

    let temp = tempfile::tempdir().expect("temporary parent");
    let cwd = temp
        .path()
        .canonicalize()
        .expect("canonical parent")
        .join("checkout");
    fs::create_dir(&cwd).expect("create checkout");
    let handle = Arc::new(File::open(&cwd).expect("hold checkout"));
    let run = || {
        let spec = RunSpec {
            child: ChildSpec::new("/bin/pwd", &cwd),
            stdin: None,
            stdout: Capture::Head(4096),
            stderr: Capture::Head(4096),
            leader_exit: LeaderExit::AwaitEof,
        }
        .with_working_directory(handle.clone());
        run_blocking(spec, Instant::now() + Duration::from_secs(5))
    };
    let RunOutcome::Exited {
        code: 0, capture, ..
    } = run()
    else {
        panic!("the held working directory should launch");
    };
    assert_eq!(
        String::from_utf8_lossy(&capture.stdout).trim_end(),
        cwd.to_str().unwrap()
    );

    fs::rename(&cwd, cwd.with_file_name("original")).expect("move original checkout");
    fs::create_dir(&cwd).expect("replace checkout");
    assert!(matches!(
        run(),
        RunOutcome::SpawnFailed(ChildError::CwdNotFound)
    ));
}

/// Block until `pid` is reported stopped, leaving that report in place.
fn await_stop(pid: i32) {
    let id = libc::id_t::try_from(pid).expect("pid");
    // SAFETY: `info` is a valid out-parameter and WNOWAIT leaves the child waitable.
    let observed = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(libc::P_PID, id, &mut info, libc::WSTOPPED | libc::WNOWAIT)
    };
    assert_eq!(observed, 0, "the stop was never reported");
}

#[test]
fn a_stopped_leader_is_not_an_exit() {
    let mut child = Command::new("sleep").arg("30").spawn().expect("sleep");
    let pid = i32::try_from(child.id()).expect("pid");
    // SAFETY: `pid` is this test's own unreaped child.
    unsafe {
        libc::kill(pid, libc::SIGSTOP);
    }
    await_stop(pid);
    let stopped = exit_observed(pid, libc::WNOHANG);
    // SAFETY: as above.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    assert!(
        matches!(stopped, Ok(false)),
        "a stopped leader was reported as exited"
    );
    assert!(
        matches!(exit_observed(pid, 0), Ok(true)),
        "a killed leader was not reported as exited"
    );
    assert!(
        child.wait().is_ok(),
        "the leader was reaped by the observation"
    );
}
