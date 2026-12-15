use super::*;
use gobby_core::git_child::GitExit;
use std::cell::Cell;

fn check_status(result: Result<GitOutput, GitChildError>, expected: Option<&str>) {
    let checkout = tempfile::tempdir().expect("temporary checkout");
    let called = Cell::new(false);
    let refusal = status_refusal(
        checkout.path(),
        checkout.path(),
        STATUS_TIMEOUT,
        |root, args, stdin, timeout| {
            called.set(true);
            assert_eq!(root, checkout.path());
            assert_eq!(
                args,
                &[OsString::from("status"), OsString::from("--porcelain")]
            );
            assert!(stdin.is_none());
            assert_eq!(timeout, Duration::from_secs(10));
            result
        },
    );
    assert!(called.get(), "status must use the bounded runner");
    assert_eq!(refusal.as_deref(), expected);
}

#[test]
fn timeout_refuses_adoption() {
    check_status(
        Err(GitChildError::TimedOut),
        Some("its status could not be read"),
    );
}

#[test]
fn spawn_failure_refuses_adoption() {
    check_status(
        Err(GitChildError::SpawnFailed),
        Some("its status could not be read"),
    );
}

#[test]
fn unsuccessful_git_exit_refuses_adoption() {
    check_status(
        Ok(GitOutput {
            status: GitExit::Code(1),
            stdout: vec![],
            stderr: vec![],
        }),
        Some("its status could not be read"),
    );
}

#[test]
fn clean_status_permits_adoption() {
    check_status(
        Ok(GitOutput {
            status: GitExit::Code(0),
            stdout: vec![],
            stderr: vec![],
        }),
        None,
    );
}
