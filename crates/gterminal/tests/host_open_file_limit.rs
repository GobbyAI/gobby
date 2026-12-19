//! The host raises its soft open-file limit at startup (#26994).
//!
//! launchd starts the host with a soft `RLIMIT_NOFILE` of 256. Each pane holds
//! descriptors in the host, so a host that keeps that limit refuses new panes once
//! about 250 files are open. A pane inherits the host's limits, so the pane's own
//! `ulimit` shows what the host runs with.
//!
//! macOS only for now: the raise the host calls is the macOS platform one. Its
//! move into gobby-core, shared with gdaemon and every unix host, is the task's
//! next pair.

#![cfg(target_os = "macos")]

use crate::host_support;

use host_support::{
    candidate_script, connect, gterm_bin, hello_control, spawn_host_binary, temp_socket_dir,
    wait_socket, wait_until_host, write_token, CONTROL_SOCKET,
};

/// The soft limit the host asks for, capped by its hard limit
/// (`SERVER_NOFILE_LIMIT_TARGET` in `platform/macos.rs`).
const NOFILE_TARGET: u64 = 8192;

#[test]
fn host_raises_a_launchd_soft_open_file_limit_at_startup() {
    let dir = temp_socket_dir();
    let token = "open-file-limit";
    write_token(dir.path(), token);
    // Start the host the way launchd does: soft limit 256, hard limit untouched.
    let launcher = candidate_script(
        dir.path(),
        "launchd-limit",
        &format!(
            "ulimit -S -n 256 || exit 97\nexec '{}' \"$@\"",
            gterm_bin().display()
        ),
    );
    let mut host = spawn_host_binary(&launcher, dir.path(), &[], &[], &[]);
    wait_socket(&dir.path().join(CONTROL_SOCKET));
    let mut stream = connect(&dir.path().join(CONTROL_SOCKET));
    let hello = hello_control(&mut stream, token);
    assert_eq!(hello["ok"], true, "{hello}");
    host_support::committed_pane(
        &mut host,
        &mut stream,
        1,
        "open-file-limit",
        "ulimit -H -n > pane-nofile-hard; ulimit -S -n > pane-nofile.tmp; \
         mv pane-nofile.tmp pane-nofile; exec sleep 30",
    );
    let soft_path = dir.path().join("pane-nofile");
    wait_until_host(&dir, "pane recorded its open-file limit", || {
        soft_path.exists()
    });
    let soft = std::fs::read_to_string(&soft_path).expect("pane soft limit");
    let hard =
        std::fs::read_to_string(dir.path().join("pane-nofile-hard")).expect("pane hard limit");
    let expected = match hard.trim() {
        "unlimited" => NOFILE_TARGET,
        value => value
            .parse::<u64>()
            .expect("numeric hard limit")
            .min(NOFILE_TARGET),
    };
    assert!(expected > 256, "hard limit {hard:?} leaves no room");
    assert_eq!(
        soft.trim(),
        expected.to_string(),
        "the host kept soft limit {soft:?} (hard {hard:?})"
    );
}
