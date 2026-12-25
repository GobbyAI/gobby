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
fn a_managed_or_listen_daemon_is_the_only_shared_host() {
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
fn a_codex_without_readable_arguments_is_no_single_session_cli() {
    let own_server = proc("codex", Some(1), Some(&["codex", "app-server"]));
    let tui = proc("codex", Some(1), Some(&["codex", "resume", "--no-daemon"]));
    let unreadable_other = proc("claude", Some(1), None);
    for process in [own_server, tui, unreadable_other] {
        assert!(is_single_session_cli(&process), "{process:?}");
    }

    let worker = proc(
        "codex",
        Some(1),
        Some(&["codex", "app-server", "--managed-daemon"]),
    );
    let unreadable = proc("codex", Some(1), None);
    let empty = proc("codex", Some(1), Some(&[]));
    for process in [worker, unreadable, empty] {
        assert!(!is_single_session_cli(&process), "{process:?}");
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

fn epoch_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_secs_f64()
}

/// A chain of shells that ends in a `cat`. Each prints its pid, then waits for the next.
#[cfg(unix)]
const CHAIN: &str = r#"echo $$; [ "$1" = 0 ] && exec cat; sh -c "$0" "$0" $(($1 - 1)); :"#;

/// Processes that live until their stdin closes. Dropping this closes it and reaps the
/// first process, which itself outwaits the rest, so a failed test leaves none behind.
#[cfg(unix)]
struct Chain {
    first: std::process::Child,
    pids: Vec<u32>,
}

#[cfg(unix)]
impl Chain {
    /// Start a process with `below` processes under it, each the parent of the next.
    fn start(below: usize, directory: &std::path::Path) -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let first = Command::new("sh")
            .args(["-c", CHAIN, CHAIN, &below.to_string()])
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sh starts");
        let mut chain = Self {
            first,
            pids: Vec::new(),
        };
        let stdout = chain.first.stdout.take().expect("stdout is piped");
        chain.pids = BufReader::new(stdout)
            .lines()
            .take(below + 1)
            .map(|line| line.expect("a pid line").parse().expect("a pid"))
            .collect();
        assert_eq!(chain.pids.len(), below + 1);
        assert_eq!(chain.pids[0], chain.first.id());
        chain
    }

    /// End every process and leave the first one unreaped.
    fn end_unreaped(&mut self) {
        drop(self.first.stdin.take());
        // SAFETY: siginfo_t is plain data, so all zeroes is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is writable, and the id is this process's own unreaped child.
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                self.first.id(),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    }
}

#[cfg(unix)]
impl Drop for Chain {
    fn drop(&mut self) {
        // `wait` closes stdin first.
        let _ = self.first.wait();
    }
}

/// `src/gobby/cli/utils_ui.py:141-153` reads the command line and the resolved working
/// directory, and `:45-63` the start time in epoch seconds.
#[test]
fn own_process_start_time_cmdline_cwd() {
    let me = std::process::id();
    let now = epoch_seconds();

    let started = table::start_time(me);
    // A test process is minutes old at most, so another epoch or unit falls outside.
    assert!(
        started.is_some_and(|started| started > now - 3600.0 && started < now + 1.0),
        "started at {started:?}, now {now}"
    );
    assert_eq!(table::cmdline(me), Some(std::env::args().collect()));
    assert_eq!(
        table::cwd(me).and_then(|path| path.canonicalize().ok()),
        std::env::current_dir()
            .and_then(|path| path.canonicalize())
            .ok()
    );
    assert!(table::is_alive(me));
}

#[cfg(unix)]
#[test]
fn another_process_reports_its_own_cmdline_and_cwd() {
    let root = tempfile::tempdir().expect("temp dir");
    let directory = root.path().join("web ui é");
    std::fs::create_dir(&directory).expect("create dir");
    let chain = Chain::start(1, &directory);
    let pid = chain.first.id();

    assert_eq!(
        table::cmdline(pid),
        Some(["sh", "-c", CHAIN, CHAIN, "1"].map(str::to_owned).to_vec())
    );
    assert_eq!(
        table::cwd(pid).and_then(|path| path.canonicalize().ok()),
        directory.canonicalize().ok()
    );
}

/// `src/gobby/cli/utils_ui.py:395` captures `parent.children(recursive=True)`, which
/// leaves out the parent itself.
#[cfg(unix)]
#[test]
fn spawned_child_listed_recursively() {
    let chain = Chain::start(2, &std::env::temp_dir());
    let sorted = |pids: Option<Vec<u32>>| {
        pids.map(|mut pids| {
            pids.sort_unstable();
            pids
        })
    };

    assert_eq!(
        sorted(table::children_recursive(chain.pids[0])),
        sorted(Some(chain.pids[1..].to_vec()))
    );
    assert_eq!(
        table::children_recursive(chain.pids[1]),
        Some(vec![chain.pids[2]])
    );
    assert_eq!(table::children_recursive(chain.pids[2]), Some(Vec::new()));
    // Another process's children are not this one's only descendants.
    let mine = table::children_recursive(std::process::id()).expect("own children");
    assert!(chain.pids.iter().all(|pid| mine.contains(pid)), "{mine:?}");
}

/// `_is_process_alive` (`src/gobby/cli/utils_process.py:238-244`) calls a zombie dead,
/// and psutil raises for a pid that names no process, however large.
#[cfg(unix)]
#[test]
fn dead_pid_not_alive() {
    let mut chain = Chain::start(1, &std::env::temp_dir());
    let pid = chain.first.id();
    assert!(table::is_alive(pid));

    chain.end_unreaped();
    assert!(!table::is_alive(pid), "a zombie is not alive");
    assert_eq!(table::cmdline(pid), None);
    assert_eq!(table::cwd(pid), None);

    drop(chain);
    // u32::MAX is -1 to a signed pid_t, which `kill` reads as every process.
    for gone in [pid, u32::MAX] {
        assert!(!table::is_alive(gone), "{gone} names no process");
        assert_eq!(table::start_time(gone), None);
        assert_eq!(table::cmdline(gone), None);
        assert_eq!(table::cwd(gone), None);
        assert_eq!(table::children_recursive(gone), None);
    }
}

/// The kernel can refuse the details of another user's process. psutil still reads its
/// status, so `_is_process_alive` (`src/gobby/cli/utils_process.py:238-244`) is true.
#[cfg(unix)]
#[test]
fn another_users_process_is_alive() {
    assert!(table::is_alive(1));
}

/// A recycled pid is told from the recorded process by its start time, so two processes
/// that start apart read apart by as much, and one process reads the same each time.
/// `src/gobby/cli/utils_ui.py:57-63` allows 1.0 s between the record and the reading.
#[cfg(unix)]
#[test]
fn pid_reuse_start_time_differs() {
    // Linux counts start times in clock ticks of 10 ms, so two may share one.
    let tick = if cfg!(target_os = "linux") { 0.01 } else { 0.0 };
    let directory = std::env::temp_dir();
    let before = epoch_seconds();
    let clock = std::time::Instant::now();

    let first = Chain::start(0, &directory);
    let first_running = clock.elapsed().as_secs_f64();
    let recorded = table::start_time(first.first.id());
    let again = table::start_time(first.first.id());
    drop(first);
    let first_gone = clock.elapsed().as_secs_f64();
    let second = Chain::start(0, &directory);
    let second_running = clock.elapsed().as_secs_f64();

    let apart = table::start_time(second.first.id())
        .zip(recorded)
        .map(|(second, first)| second - first);
    let least = first_gone - first_running - tick;
    let most = second_running + tick;
    assert!(
        apart.is_some_and(|apart| apart > least && apart < most),
        "apart by {apart:?}, not by {least} to {most}"
    );
    assert_eq!(again, recorded);
    // Linux adds a boot time in whole seconds.
    assert!(
        recorded.is_some_and(|at| at > before - 1.1 && at < before + first_running + 1.1),
        "recorded {recorded:?}, spawned after {before}"
    );
}

/// psutil 6.1.1 `Process.children` (`psutil/__init__.py:985-1012`) compares each start
/// time with the first process's, equal ones included, and stops below one it drops.
#[test]
fn recycled_pid_is_not_a_descendant() {
    let started = BTreeMap::from([
        (100, 10.0),
        (200, 10.0),
        (300, 12.0),
        (400, 5.0),
        (500, 13.0),
        (700, 14.0),
        (900, 15.0),
    ]);
    let parents = [
        (900, 1),
        (700, 600),
        (600, 100),
        (500, 400),
        (400, 100),
        (300, 200),
        (200, 100),
        (100, 1),
    ];

    let mut found = table::descendants(100, &parents, |pid| started.get(&pid).copied());
    found.sort_unstable();

    assert_eq!(found, [200, 300]);
}

/// Pids recycled while the table is read can make a cycle, which must not hang.
#[test]
fn descendants_of_a_cycle_end() {
    let parents = [(100, 300), (200, 100), (300, 200)];

    let found = table::descendants(100, &parents, |_| Some(1.0));

    for below in [200, 300] {
        assert_eq!(
            found.iter().filter(|&&pid| pid == below).count(),
            1,
            "{below} in {found:?}"
        );
    }
}

/// psutil 6.1.1 `_pslinux.py:1785-1801` and `:1956-1964`: the start ticks are the 20th
/// field after the name's last parenthesis, counted from the boot time.
#[test]
fn linux_start_time_is_ticks_after_boot() {
    let stat = "4242 (my (droid) x) S 77 4242 4242 0 -1 4194560 \
                10 11 12 13 14 15 16 17 20 0 1 0 8901234 23 24";
    let boot = 1_700_000_000.0;

    let started = table::linux_start_time(stat, boot, 100);

    assert!(
        started.is_some_and(|started| (started - 1_700_089_012.34).abs() < 0.001),
        "{started:?}"
    );
    assert_eq!(table::linux_start_time("4242 (x) S 77", boot, 100), None);
}

/// psutil 6.1.1 `_pslinux.py:1631-1641`: the boot time is the `btime` in `/proc/stat`.
#[test]
fn linux_boot_time_is_btime_in_system_stat() {
    let system = "cpu  1 2 3\nctxt 5\nbtime 1700000000\nprocesses 9\n";

    assert_eq!(table::linux_boot_time(system), Some(1_700_000_000.0));
    assert_eq!(table::linux_boot_time("cpu  1 2 3\n"), None);
}

/// The value is 2024-01-01T00:00:00.5Z, 13,348,540,800.5 s after 1601.
#[test]
fn windows_filetime_is_read_as_epoch_seconds() {
    let seconds = table::filetime_seconds(133_485_408_005_000_000);

    assert!((seconds - 1_704_067_200.5).abs() < 0.001, "{seconds}");
}

#[test]
fn a_codex_listen_daemon_is_a_shared_host() {
    for argv in [
        &["codex", "app-server", "--listen", "unix:///s.sock"][..],
        &["codex", "app-server", "--listen=unix:///s.sock"],
        &[
            "codex",
            "app-server",
            "--analytics-default-enabled",
            "--listen",
            "unix:///s.sock",
        ],
    ] {
        let daemon = proc("codex", Some(1), Some(argv));
        assert!(is_codex_shared_host(&daemon), "{daemon:?}");
    }
    for argv in [
        &["codex", "app-server"][..],
        &["codex", "app-server", "--listen", "ws://127.0.0.1:1"],
        &["codex", "app-server", "--listen"],
        &["codex", "app-server", "--listen", "unix://"],
        &["codex", "app-server", "--listen=unix://"],
        &["codex", "app-server", "--listen", "--foo", "unix:///s.sock"],
        &[
            "codex",
            "--profile",
            "app-server",
            "--listen",
            "unix:///s.sock",
        ],
        &["codex", "--listen", "unix:///s.sock"],
    ] {
        let process = proc("codex", Some(1), Some(argv));
        assert!(!is_codex_shared_host(&process), "{process:?}");
    }
    let unreadable = proc("codex", Some(1), None);
    assert!(!is_codex_shared_host(&unreadable));
    let other = proc(
        "claude",
        Some(1),
        Some(&["claude", "app-server", "--listen", "unix:///s"]),
    );
    assert!(!is_codex_shared_host(&other));
}
