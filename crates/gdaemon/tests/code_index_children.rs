//! Run the real job launchers in a disposable owner with the candidate watchdog.
#![cfg(unix)]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gobby_codeindex::jobs::maintenance::{GcodeCliReindexer, Reindexer};
use gobby_codeindex::jobs::sync::Projector;
use gobby_codeindex::jobs::sync_hub::GcodeCliProjector;
use gobby_codeindex::jobs::{JobSlot, JobSpec, run_blocking};
use gobby_core::child::ProviderEnvironment;
use gobby_core::periodic::NativeStop;
use gobby_test_support::full_daemon::pid_alive;

const OWNER: &str = "GOBBY_TEST_CODE_INDEX_OWNER";

#[test]
fn sync_child_dies_with_its_owner() {
    // test-quality: allow NO_ASSERTION -- owner_loss verifies the owner was killed and asserts that its child was reaped.
    owner_loss("sync_child_dies_with_its_owner", false);
}

#[test]
fn maintenance_child_dies_with_its_owner() {
    // test-quality: allow NO_ASSERTION -- owner_loss verifies the owner was killed and asserts that its child was reaped.
    owner_loss("maintenance_child_dies_with_its_owner", true);
}

fn owner_loss(test: &str, maintenance: bool) {
    if let Some(root) = std::env::var_os(OWNER) {
        run_owner(Path::new(&root), maintenance);
        return;
    }
    let dir = tempfile::tempdir().expect("isolated owner");
    let root = dir.path();
    symlink(env!("CARGO_BIN_EXE_gdaemon"), root.join("gdaemon"))
        .expect("install the candidate watchdog in the fixture");
    let binary = root.join("gcode");
    std::fs::write(
        &binary,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
echo "$$" > pid
remaining=1000
while [ ! -e release ]; do
    remaining=$((remaining - 1))
    [ "$remaining" -gt 0 ] || exit 1
    sleep 0.02
done
touch committed
"#,
    )
    .expect("write the isolated child");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
        .expect("make the child executable");
    let mut owner = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact"])
        .env(OWNER, root)
        .env("GOBBY_NATIVE_BIN_DIR", root)
        .env("GOBBY_HOME", root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the disposable owner");
    let until = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Ok(text) = std::fs::read_to_string(root.join("pid"))
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break Some(pid);
        }
        if Instant::now() >= until || owner.try_wait().expect("owner status").is_some() {
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if owner.try_wait().expect("owner status").is_none() {
        owner
            .kill()
            .expect("end the owner without a cooperative stop");
    }
    owner.wait().expect("reap the owner");
    let pid = pid.expect("child started before the owner died");
    let until = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    let survived = pid_alive(pid);
    std::fs::write(root.join("release"), "").expect("release any surviving child");
    let until = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !root.join("committed").exists(),
        "child wrote after the owner died"
    );
    assert!(!survived, "child survived the death of the owner");
}

fn run_owner(root: &Path, maintenance: bool) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("owner runtime");
    let spec = JobSpec {
        name: "code-index-owner-test",
        timeout_key: "code_index.test_timeout_seconds",
    };
    let (_sender, stop) = tokio::sync::watch::channel(false);
    let root = root.to_owned();
    let timeout = Duration::from_secs(30);
    runtime.block_on(run_blocking(
        &spec,
        &JobSlot::default(),
        timeout,
        NativeStop(stop),
        move |_| {
            let binary = root.join("gcode");
            let env = ProviderEnvironment::new();
            if maintenance {
                GcodeCliReindexer::new(binary).reindex(&root, &env, timeout);
            } else {
                let _ = GcodeCliProjector::new(binary, env).sync_graph(&root, "src/a.rs", timeout);
            }
            Ok(())
        },
    ));
}
