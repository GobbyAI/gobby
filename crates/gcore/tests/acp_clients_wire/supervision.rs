use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::fixtures::{document, supervisor};

struct ProviderTree {
    owner: Child,
    pids: Vec<i32>,
}

pub fn alive(pid: i32) -> bool {
    // SAFETY: A positive fixture PID and signal zero only query its existence.
    pid > 0 && (unsafe { libc::kill(pid, 0) }) == 0
}

async fn launch_tree() -> (tempfile::TempDir, ProviderTree) {
    let scratch = tempfile::tempdir().expect("isolated supervision scratch");
    std::fs::write(scratch.path().join("fixture-alive"), b"").unwrap();
    let observation = scratch.path().join("provider-pids.json");
    let mut owner = Command::new(supervisor().executable)
        .arg("--fixture-owner")
        .arg(&observation)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn fixture owner");
    let mut ready = String::new();
    let mut stdout = BufReader::new(owner.stdout.take().expect("fixture readiness stdout"));
    tokio::time::timeout(Duration::from_secs(20), stdout.read_line(&mut ready))
        .await
        .expect("fixture readiness timeout")
        .expect("read fixture readiness");
    let pids: Vec<i32> = if observation.is_file() {
        serde_json::from_value(document(&observation)).expect("isolated fixture PIDs")
    } else {
        Vec::new()
    };
    let tree = ProviderTree { owner, pids };
    assert_eq!(
        ready, "ready\n",
        "the provider never completed its handshake"
    );
    assert_eq!(tree.pids.len(), 2);
    assert!(tree.pids.iter().all(|&pid| alive(pid)));
    (scratch, tree)
}

async fn provider_tree_exits(tree: &ProviderTree) -> bool {
    tokio::time::timeout(Duration::from_secs(20), async {
        while tree.pids.iter().any(|&pid| alive(pid)) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn acp_cli_dies_with_a_hard_killed_owner() {
    let (_scratch, mut tree) = launch_tree().await;
    tree.owner
        .kill()
        .await
        .expect("hard-kill isolated fixture owner");
    assert!(
        provider_tree_exits(&tree).await,
        "a fixture provider process survived the owner"
    );
}

#[tokio::test]
async fn supervisor_reaps_child_tree_before_restart() {
    let (scratch, mut prior) = launch_tree().await;
    std::fs::write(scratch.path().join("abort-provider"), b"").unwrap();
    assert!(
        provider_tree_exits(&prior).await,
        "old provider survived abort"
    );
    drop(prior.owner.stdin.take());
    assert!(
        prior
            .owner
            .wait()
            .await
            .expect("reap fixture owner")
            .success()
    );
    let (_next_scratch, mut next) = launch_tree().await;
    drop(next.owner.stdin.take());
    assert!(
        next.owner
            .wait()
            .await
            .expect("reap fixture owner")
            .success()
    );
    assert!(
        provider_tree_exits(&next).await,
        "new provider survived EOF"
    );
}

#[tokio::test]
async fn supervisor_does_not_spawn_after_owner_disappears() {
    let scratch = tempfile::tempdir().expect("isolated supervision scratch");
    std::fs::write(scratch.path().join("fixture-alive"), b"").unwrap();
    let observation = scratch.path().join("provider-pids.json");
    let mut owner = Command::new(supervisor().executable)
        .arg("--fixture-owner-before-start")
        .arg(&observation)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn gated fixture owner");
    let arrived = scratch.path().join("watchdog-arrived");
    // test-quality: allow SLEEP_IN_TEST -- bounded polls for watchdog markers from an isolated process that outlives its owner
    let wait = tokio::time::timeout(Duration::from_secs(20), async {
        while !arrived.is_file() {
            if owner.try_wait().unwrap().is_some() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    })
    .await
    .expect("wait for the watchdog dispatch");
    assert!(wait, "watchdog dispatch never started");
    owner
        .kill()
        .await
        .expect("hard-kill fixture owner before watchdog starts");
    std::fs::write(scratch.path().join("watchdog-release"), b"").unwrap();
    let returned = scratch.path().join("watchdog-returned");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !returned.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("orphaned watchdog returned");
    assert!(
        !observation.exists(),
        "provider started after its owner had exited"
    );
}

async fn run_fixture(args: &[&str]) -> std::process::Output {
    Command::new(supervisor().executable)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run the supervisor fixture")
}

#[tokio::test]
async fn fixture_lists_no_tests_for_forwarded_test_runner_arguments() {
    // `cargo test -p gobby-core -- <args>` forwards libtest arguments to this
    // harness-free target too; it owns no tests, so it must answer like an empty
    // harness instead of failing the whole run.
    for args in [
        &["--skip", "x"][..],
        &["--quiet"],
        &["--skip", "x", "--quiet"],
        &["--list", "--format", "terse"],
        &["--list", "--format", "terse", "--ignored"],
    ] {
        let output = run_fixture(args).await;
        assert!(
            output.status.success(),
            "fixture failed for forwarded {args:?}: {:?}",
            output.status
        );
        assert!(
            output.stdout.is_empty(),
            "fixture printed for forwarded {args:?}"
        );
    }
}

#[tokio::test]
async fn fixture_modes_still_require_their_arguments() {
    for mode in [
        "--acp-supervisor",
        "--fixture-delayed-supervisor",
        "--fixture-owner",
        "--fixture-owner-before-start",
        "--fixture-provider",
        "--fixture-descendant",
    ] {
        let output = run_fixture(&[mode]).await;
        assert!(
            !output.status.success(),
            "fixture mode {mode} ran without its argument"
        );
    }
    let output = run_fixture(&["--acp-supervisor", "endpoint", "extra"]).await;
    assert!(
        !output.status.success(),
        "the supervisor mode accepted an extra argument"
    );
}
