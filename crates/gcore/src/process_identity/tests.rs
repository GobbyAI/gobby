use super::*;
use std::collections::BTreeMap;

fn proc(name: &str, parent: Option<u32>, argv: Option<&[&str]>) -> ProcessInfo {
    ProcessInfo {
        parent,
        name: name.to_owned(),
        argv: argv.map(|args| args.iter().map(|arg| (*arg).to_owned()).collect()),
    }
}

fn table(entries: Vec<(u32, ProcessInfo)>) -> impl Fn(u32) -> Option<ProcessInfo> {
    let map: BTreeMap<u32, ProcessInfo> = entries.into_iter().collect();
    move |pid| map.get(&pid).cloned()
}

#[test]
fn non_droid_process_is_its_own_cli() {
    let lookup = table(vec![(100, proc("claude", Some(1), Some(&["claude"])))]);

    assert_eq!(stable_cli_pid_with(100, lookup), Some(100));
}

#[test]
fn droid_exec_backend_resolves_to_the_droid_tui_parent() {
    let lookup = table(vec![
        (200, proc("droid", Some(100), Some(&["droid", "exec"]))),
        (100, proc("droid", Some(1), Some(&["droid"]))),
    ]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(100));
}

#[test]
fn headless_droid_exec_under_droid_stays_its_own_cli() {
    let lookup = table(vec![
        (
            200,
            proc("droid", Some(100), Some(&["droid", "exec", "task"])),
        ),
        (
            100,
            proc("droid", Some(1), Some(&["droid", "exec", "--auto"])),
        ),
    ]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(200));
}

#[test]
fn droid_under_a_non_droid_parent_stays_its_own_cli() {
    let lookup = table(vec![
        (200, proc("droid", Some(100), Some(&["droid"]))),
        (100, proc("zsh", Some(1), Some(&["-zsh"]))),
    ]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(200));
}

#[test]
fn unreadable_own_process_fails_closed() {
    let lookup = table(Vec::new());

    assert_eq!(stable_cli_pid_with(200, lookup), None);
}

#[test]
fn unreadable_parent_falls_back_to_the_process() {
    let lookup = table(vec![(200, proc("droid", Some(100), Some(&["droid"])))]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(200));
}

#[test]
fn parent_without_readable_arguments_falls_back_to_the_process() {
    let lookup = table(vec![
        (200, proc("droid", Some(100), Some(&["droid"]))),
        (100, proc("droid", Some(1), None)),
    ]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(200));
}

#[test]
fn parent_with_only_a_program_name_is_the_cli() {
    let lookup = table(vec![
        (200, proc("droid", Some(100), Some(&["droid"]))),
        (100, proc("droid", Some(1), Some(&["droid"]))),
    ]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(100));
}

#[test]
fn droid_without_a_parent_stays_its_own_cli() {
    let lookup = table(vec![(200, proc("droid", None, Some(&["droid"])))]);

    assert_eq!(stable_cli_pid_with(200, lookup), Some(200));
}

#[cfg(any(target_os = "linux", test))]
#[test]
fn stat_takes_the_name_between_the_first_and_last_paren() {
    assert_eq!(
        parse_stat("4242 (my (droid) x) S 77 4242 4242 0 -1 4194560"),
        Some(("my (droid) x".to_owned(), 77))
    );
}

#[cfg(any(target_os = "linux", test))]
#[test]
fn cmdline_splits_nul_terminated_arguments() {
    assert_eq!(parse_cmdline(b"droid\0exec\0"), vec!["droid", "exec"]);
    assert!(parse_cmdline(b"").is_empty());
}

#[cfg(any(target_os = "macos", test))]
#[test]
fn procargs_reads_arguments_after_the_exec_path_and_padding() {
    let mut buffer = 2_i32.to_ne_bytes().to_vec();
    buffer.extend_from_slice(b"/usr/local/bin/droid\0\0\0droid\0exec\0PATH=/bin\0");

    assert_eq!(
        parse_procargs2(&buffer),
        Some(vec!["droid".to_owned(), "exec".to_owned()])
    );
}

#[cfg(any(target_os = "macos", test))]
#[test]
fn procargs_refuses_a_buffer_shorter_than_its_argc() {
    let mut buffer = 3_i32.to_ne_bytes().to_vec();
    buffer.extend_from_slice(b"/usr/local/bin/droid\0\0\0droid\0exec\0");

    assert_eq!(parse_procargs2(&buffer), None);
}

#[cfg(unix)]
#[test]
fn live_process_reports_its_parent_and_arguments() {
    let me = std::process::id();
    // SAFETY: getppid has no preconditions and cannot fail.
    let parent = unsafe { libc::getppid() } as u32;

    let info = process_info(me).expect("own process info is readable");

    assert_eq!(info.parent, Some(parent));
    assert!(info.argv.is_some_and(|argv| !argv.is_empty()));
    assert_eq!(stable_cli_pid(me), Some(me));
    assert_eq!(current_cli_pid(), stable_cli_pid(parent));
}

#[test]
fn only_a_codex_managed_daemon_worker_is_the_shared_host() {
    let worker = proc(
        "codex",
        Some(1),
        Some(&["codex", "app-server", "--managed-daemon"]),
    );
    let own_server = proc("codex", Some(1), Some(&["codex", "app-server"]));
    let no_daemon_tui = proc("codex", Some(1), Some(&["codex", "resume", "--no-daemon"]));
    let unreadable = proc("codex", Some(1), None);
    let other = proc("claude", Some(1), Some(&["claude", "--managed-daemon"]));

    assert!(is_codex_shared_host(&worker));
    for process in [own_server, no_daemon_tui, unreadable, other] {
        assert!(!is_codex_shared_host(&process), "{process:?}");
    }
}

#[test]
fn a_test_process_parent_is_not_the_shared_host() {
    assert!(!parent_is_codex_shared_host());
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn check_live_birth_identity(pid: u32, expected_name: &str) {
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    let identity = process_birth_identity(pid).expect("live process birth identity is readable");
    assert_eq!(identity.name, expected_name);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    assert!(identity.created_at > 0.0 && identity.created_at <= now.as_secs_f64());
    assert!(process_matches_record(
        pid,
        Some(&json!(identity.created_at)),
        Some(expected_name),
    ));
    assert!(process_matches_record(
        pid,
        Some(&json!((identity.created_at + 0.75).to_string())),
        Some(expected_name),
    ));
    for incorrect_time in [
        None,
        Some(json!(identity.created_at + 1.0)),
        Some(json!(identity.created_at - 120.0)),
        Some(json!(true)),
        Some(json!("unparseable")),
        Some(json!("NaN")),
        Some(json!([])),
    ] {
        assert!(!process_matches_record(
            pid,
            incorrect_time.as_ref(),
            Some(expected_name),
        ));
    }
    for incorrect_name in [None, Some("different-process-name")] {
        assert!(!process_matches_record(
            pid,
            Some(&json!(identity.created_at)),
            incorrect_name,
        ));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_birth_probe_uses_psutil_name_for_truncated_comm() {
    let exe = std::env::current_exe().expect("resolve test executable");
    let basename = exe.file_name().unwrap().to_str().unwrap();
    let comm = std::fs::read_to_string("/proc/self/comm").expect("read test process comm");
    let short_name = comm.trim_end_matches('\n');
    assert_eq!(short_name.len(), 15, "fixture must exercise truncation");
    assert!(basename.len() > short_name.len() && basename.starts_with(short_name));
    let pid = std::process::id();
    let recording = std::process::Command::new("uv")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("GOBBY_TEST_PROTECT", "1")
        .args([
            "run",
            "--no-sync",
            "python",
            "-c",
            r#"
import json
import sys
from gobby.hooks.terminal_context import _record_parent_process_identity

context = {"parent_pid": int(sys.argv[1])}
_record_parent_process_identity(
    context, external_id=None, cwd=None, seat_available=None,
    cleared_seat_owner=None, startup_thread=False,
)
print(json.dumps(context))
"#,
        ])
        .arg(pid.to_string())
        .output()
        .expect("run Python terminal context oracle against the private test process");
    assert!(
        recording.status.success(),
        "terminal context oracle exited with {}",
        recording.status
    );
    let context: serde_json::Value = serde_json::from_slice(&recording.stdout).unwrap();
    assert_eq!(context["parent_pid"], pid);
    assert_eq!(context["parent_name"], basename);
    assert!(process_matches_record(
        pid,
        context.get("parent_create_time"),
        context["parent_name"].as_str(),
    ));
    check_live_birth_identity(pid, basename);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_birth_probe_refuses_an_exited_unreaped_child() {
    let mut child = std::process::Command::new("/bin/true")
        .spawn()
        .expect("start a private test child");
    let pid = child.id();
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
    // SAFETY: pid is our child and info points to writable storage for waitid.
    let waited = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    let identity = process_birth_identity(pid);
    child.wait().expect("reap the private test child");
    assert_eq!(waited, 0, "observe the exit without reaping");
    assert!(identity.is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_birth_probe_matches_process_name_and_time() {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("start a private test child");
    let pid = child.id();
    let checked = std::panic::catch_unwind(|| check_live_birth_identity(pid, "sleep"));
    child.kill().expect("stop the private test child");
    child.wait().expect("reap the private test child");
    assert!(process_birth_identity(pid).is_none());
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(target_os = "windows")]
#[test]
fn windows_birth_probe_matches_executable_basename_and_time() {
    let exe = std::env::current_exe().expect("resolve test executable");
    check_live_birth_identity(
        std::process::id(),
        exe.file_name().unwrap().to_str().unwrap(),
    );
}

#[test]
fn missing_process_never_matches_a_record() {
    assert!(process_birth_identity(u32::MAX).is_none());
    assert!(!process_matches_record(
        u32::MAX,
        Some(&serde_json::json!("1767225600.0")),
        Some("missing"),
    ));
}
