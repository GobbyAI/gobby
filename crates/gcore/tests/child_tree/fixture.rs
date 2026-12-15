//! The harness-free native child for `child_tree`. Every mode reports through files in a
//! directory the test owns, each written whole (temporary name, then rename), so a reader never
//! sees a partial report.
//!
//! - `--print-env`: writes every variable received as `key NUL value NUL` to stdout.
//! - `--sleep`: sleeps until killed.
//! - `--tree <dir> <bytes>`: reports `leader.pid`, starts a grandchild (`--sleep`) that holds
//!   stdout and stderr, reports `grandchild.pid`, writes `<bytes>` bytes to each stream, reports
//!   `ready`, then sleeps.
//! - `--escapee <dir>`: reports `leader.pid`, starts a grandchild that leaves the group with
//!   `setsid` and reports `escapee.pid`, reports `ready`, then sleeps.
//! - `--child-watchdog <endpoint>`: the shared watchdog, so the fixture can host owned children.
//! - `--stdio-echo <code>`: reads stdin to its end, writes `out:` and the input to stdout and
//!   `err:` and the input to stderr, then exits `<code>`.
//! - `--term-log <dir> <ignore|exit>`: installs TERM and INT handlers, reports `leader.pid` and
//!   `ready`, then every 20 ms appends a beat to `beat.log`; the first TERM appends to `term.log`
//!   and, in `exit` mode, exits 0; the first INT appends to `int.log`.
//! - `--exit-holding <dir> <bytes>`: starts a grandchild (`--sleep`) that holds stdout, reports
//!   `grandchild.pid`, writes `<bytes>` bytes to stdout and exits 0.
//! - `--exit-pipeless <dir>`: starts a grandchild (`--term-log <dir> exit`) on null stdio,
//!   reports `grandchild.pid`, waits for its `ready` and exits 0, so the run sees EOF while the
//!   grandchild lives. The grandchild's own `leader.pid` report names the grandchild.
//! - `--self-kill`: sends itself SIGKILL (Unix) or exits 9 (elsewhere).
//! - `--overfill <bytes> <code>`: writes `<bytes>` pattern bytes to stdout and to stderr in
//!   alternating chunks, then exits `<code>`.
//! - `--stdin-and-sigxfsz <dir>`: reads stdin to its end, reports the byte count in `stdin.len`
//!   and the SIGXFSZ disposition it started with in `sigxfsz` (`default`, `ignored`, `handled`).
//! - `--argv-cwd <dir> <args>...`: reports its working directory in `cwd` and the arguments
//!   after `<dir>`, raw and NUL-terminated, in `argv`.
//! - `--beat-tree <dir>`: reports `leader.pid`, starts a grandchild (`--sleep`) and reports
//!   `grandchild.pid`, reports `ready`, then every 20 ms appends a beat to `beat.log`, keeping
//!   the default response to every signal.
//! - `--fds <dir>` (Unix): before opening anything, reports its open descriptors, ascending and
//!   space-separated, in `fds`; then reports `leader.pid` and `ready`, and sleeps.
//! - `--ctrl-log <dir>` (Windows): `--beat-tree` that also handles console control events: each
//!   `CTRL_BREAK_EVENT` is ignored and its first arrival appends to `break.log`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TERMED: AtomicBool = AtomicBool::new(false);
static INTED: AtomicBool = AtomicBool::new(false);

fn main() -> ExitCode {
    if let Some(code) = gobby_core::child::dispatch_watchdog() {
        // A watchdog started in a directory holding `watchdog.record` reports what it returned.
        if Path::new("watchdog.record").exists() {
            let _ = std::fs::write("watchdog.status", code.to_string());
        }
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |index: usize| args.get(index).map(String::as_str);
    match (arg(0), arg(1), arg(2)) {
        (Some("--print-env"), None, None) => print_env(),
        (Some("--sleep"), None, None) => sleep_forever(),
        (Some("--tree"), Some(dir), Some(bytes)) => tree(Path::new(dir), count(bytes)),
        (Some("--escapee"), Some(dir), None) => escapee(Path::new(dir)),
        (Some("--setsid-sleep"), Some(dir), None) => setsid_sleep(Path::new(dir)),
        (Some("--term-log"), Some(dir), Some(mode)) => term_log(Path::new(dir), mode == "exit"),
        (Some("--exit-holding"), Some(dir), Some(bytes)) => {
            exit_holding(Path::new(dir), count(bytes))
        }
        (Some("--exit-pipeless"), Some(dir), None) => exit_pipeless(Path::new(dir)),
        (Some("--self-kill"), None, None) => self_kill(),
        (Some("--stdio-echo"), Some(code), None) => stdio_echo(code.parse().unwrap_or(1)),
        (Some("--overfill"), Some(bytes), Some(code)) => {
            overfill(count(bytes), code.parse().unwrap_or(1))
        }
        (Some("--stdin-and-sigxfsz"), Some(dir), None) => stdin_and_sigxfsz(Path::new(dir)),
        (Some("--argv-cwd"), Some(dir), _) => argv_cwd(Path::new(dir)),
        (Some("--beat-tree"), Some(dir), None) => beat_tree(Path::new(dir)),
        #[cfg(unix)]
        (Some("--fds"), Some(dir), None) => fds(Path::new(dir)),
        #[cfg(windows)]
        (Some("--ctrl-log"), Some(dir), None) => ctrl_log(Path::new(dir)),
        // Any other command line is a test runner running or listing this target (`cargo test`
        // with or without harness flags, nextest's `--list`): it holds no tests.
        _ => ExitCode::SUCCESS,
    }
}

fn count(text: &str) -> usize {
    text.parse().unwrap_or(0)
}

fn report(dir: &Path, name: &str, contents: &str) {
    let temporary = dir.join(format!(".{name}.{}", std::process::id()));
    if std::fs::write(&temporary, contents).is_ok() {
        let _ = std::fs::rename(&temporary, dir.join(name));
    }
}

fn append(path: &Path, line: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

fn me() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("child_tree_fixture"))
}

fn sleep_forever() -> ExitCode {
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn print_env() -> ExitCode {
    let mut out = Vec::new();
    for (key, value) in std::env::vars_os() {
        out.extend_from_slice(key.as_encoded_bytes());
        out.push(0);
        out.extend_from_slice(value.as_encoded_bytes());
        out.push(0);
    }
    match std::io::stdout().lock().write_all(&out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Starts `--sleep` sharing this process's stdout and stderr and reports its pid; the handle is
/// dropped without waiting, so the grandchild outlives this process.
fn hold_streams(dir: &Path) -> bool {
    match Command::new(me())
        .arg("--sleep")
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            report(dir, "grandchild.pid", &child.id().to_string());
            true
        }
        Err(_) => false,
    }
}

fn write_bytes(stream: &mut impl Write, byte: u8, bytes: usize) {
    let chunk = [byte; 4096];
    let mut left = bytes;
    while left > 0 {
        let size = left.min(chunk.len());
        if stream.write_all(&chunk[..size]).is_err() {
            return;
        }
        left -= size;
    }
    let _ = stream.flush();
}

fn tree(dir: &Path, bytes: usize) -> ExitCode {
    report(dir, "leader.pid", &std::process::id().to_string());
    if !hold_streams(dir) {
        return ExitCode::FAILURE;
    }
    write_bytes(&mut std::io::stdout().lock(), b'o', bytes);
    write_bytes(&mut std::io::stderr().lock(), b'e', bytes);
    report(dir, "ready", "");
    sleep_forever()
}

fn escapee(dir: &Path) -> ExitCode {
    report(dir, "leader.pid", &std::process::id().to_string());
    let started = Command::new(me())
        .args(["--setsid-sleep".as_ref(), dir.as_os_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if started.is_err() {
        return ExitCode::FAILURE;
    }
    while !dir.join("escapee.pid").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    report(dir, "ready", "");
    sleep_forever()
}

fn setsid_sleep(dir: &Path) -> ExitCode {
    #[cfg(unix)]
    // SAFETY: setsid takes no arguments and only changes this process's session and group.
    unsafe {
        libc::setsid();
    }
    report(dir, "escapee.pid", &std::process::id().to_string());
    sleep_forever()
}

#[cfg(unix)]
extern "C" fn on_term(_: libc::c_int) {
    TERMED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
extern "C" fn on_int(_: libc::c_int) {
    INTED.store(true, Ordering::SeqCst);
}

fn term_log(dir: &Path, exit_on_term: bool) -> ExitCode {
    #[cfg(unix)]
    // SAFETY: the handlers only store to atomics, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_int as *const () as libc::sighandler_t);
    }
    report(dir, "leader.pid", &std::process::id().to_string());
    report(dir, "ready", "");
    let mut logged = false;
    let mut int_logged = false;
    loop {
        append(&dir.join("beat.log"), &now_ms().to_string());
        if !int_logged && INTED.load(Ordering::SeqCst) {
            int_logged = true;
            append(&dir.join("int.log"), &now_ms().to_string());
        }
        if !logged && TERMED.load(Ordering::SeqCst) {
            logged = true;
            append(&dir.join("term.log"), &now_ms().to_string());
            if exit_on_term {
                return ExitCode::SUCCESS;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn beat_tree(dir: &Path) -> ExitCode {
    report(dir, "leader.pid", &std::process::id().to_string());
    if !hold_streams(dir) {
        return ExitCode::FAILURE;
    }
    report(dir, "ready", "");
    loop {
        beat(dir);
    }
}

/// One beat: appends to `beat.log`, then waits 20 ms.
fn beat(dir: &Path) {
    append(&dir.join("beat.log"), &now_ms().to_string());
    std::thread::sleep(Duration::from_millis(20));
}

#[cfg(windows)]
static BROKEN: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
unsafe extern "system" fn on_ctrl(event: u32) -> windows_sys::core::BOOL {
    if event == windows_sys::Win32::System::Console::CTRL_BREAK_EVENT {
        BROKEN.store(true, Ordering::SeqCst);
        return 1;
    }
    0
}

#[cfg(windows)]
fn ctrl_log(dir: &Path) -> ExitCode {
    // SAFETY: the handler only stores to an atomic and stays valid for the process's lifetime.
    if unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0
    {
        return ExitCode::FAILURE;
    }
    report(dir, "leader.pid", &std::process::id().to_string());
    if !hold_streams(dir) {
        return ExitCode::FAILURE;
    }
    report(dir, "ready", "");
    let mut logged = false;
    loop {
        if !logged && BROKEN.load(Ordering::SeqCst) {
            logged = true;
            append(&dir.join("break.log"), &now_ms().to_string());
        }
        beat(dir);
    }
}

fn exit_holding(dir: &Path, bytes: usize) -> ExitCode {
    if !hold_streams(dir) {
        return ExitCode::FAILURE;
    }
    write_bytes(&mut std::io::stdout().lock(), b'o', bytes);
    ExitCode::SUCCESS
}

fn exit_pipeless(dir: &Path) -> ExitCode {
    let spawned = Command::new(me())
        .arg("--term-log")
        .arg(dir)
        .arg("exit")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(child) = spawned else {
        return ExitCode::FAILURE;
    };
    report(dir, "grandchild.pid", &child.id().to_string());
    for _ in 0..1500 {
        if dir.join("ready").exists() {
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    ExitCode::FAILURE
}

fn stdio_echo(code: u8) -> ExitCode {
    let mut input = Vec::new();
    let _ = std::io::stdin().lock().read_to_end(&mut input);
    let mut out = b"out:".to_vec();
    out.extend(&input);
    let mut err = b"err:".to_vec();
    err.extend(&input);
    let _ = std::io::stdout().lock().write_all(&out);
    let _ = std::io::stderr().lock().write_all(&err);
    ExitCode::from(code)
}

fn self_kill() -> ExitCode {
    #[cfg(unix)]
    // SAFETY: kill with this process's own pid and a valid signal number.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
    ExitCode::from(9)
}

/// The byte at `index` of a stream's pattern; stdout and stderr use different patterns.
fn pattern(index: usize, stderr: bool) -> u8 {
    let step = if stderr { 7 } else { 1 };
    ((index * step) % 251) as u8
}

fn overfill(bytes: usize, code: u8) -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let mut written = 0;
    while written < bytes {
        let size = (bytes - written).min(8192);
        let out: Vec<u8> = (written..written + size)
            .map(|i| pattern(i, false))
            .collect();
        let err: Vec<u8> = (written..written + size)
            .map(|i| pattern(i, true))
            .collect();
        if stdout.write_all(&out).is_err() || stderr.write_all(&err).is_err() {
            return ExitCode::FAILURE;
        }
        written += size;
    }
    let _ = stdout.flush();
    let _ = stderr.flush();
    ExitCode::from(code)
}

fn stdin_and_sigxfsz(dir: &Path) -> ExitCode {
    let disposition = sigxfsz_disposition();
    let mut input = Vec::new();
    let read = std::io::stdin().read_to_end(&mut input);
    report(dir, "sigxfsz", disposition);
    match read {
        Ok(_) => {
            report(dir, "stdin.len", &input.len().to_string());
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}

fn argv_cwd(dir: &Path) -> ExitCode {
    let mut argv = Vec::new();
    for arg in std::env::args_os().skip(3) {
        argv.extend_from_slice(arg.as_encoded_bytes());
        argv.push(0);
    }
    let Ok(cwd) = std::env::current_dir() else {
        return ExitCode::FAILURE;
    };
    let temporary = dir.join(format!(".argv.{}", std::process::id()));
    if std::fs::write(&temporary, &argv).is_err()
        || std::fs::rename(&temporary, dir.join("argv")).is_err()
    {
        return ExitCode::FAILURE;
    }
    report(dir, "cwd", &cwd.to_string_lossy());
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn sigxfsz_disposition() -> &'static str {
    // SAFETY: a null new action only reads the current disposition into `current`.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGXFSZ, std::ptr::null(), &mut current) != 0 {
            return "unknown";
        }
        match current.sa_sigaction {
            libc::SIG_DFL => "default",
            libc::SIG_IGN => "ignored",
            _ => "handled",
        }
    }
}

#[cfg(not(unix))]
fn sigxfsz_disposition() -> &'static str {
    "default"
}

#[cfg(unix)]
fn fds(dir: &Path) -> ExitCode {
    // SAFETY: `sysconf` and `F_GETFD` only query this process; no descriptor is opened.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    // An error or an indeterminate limit (-1) scans the whole fallback range, never just 0..3.
    let limit = match i32::try_from(limit) {
        Ok(limit) if limit > 0 => limit.clamp(3, 65_536),
        _ => 65_536,
    };
    let open: Vec<String> = (0..limit)
        // SAFETY: as above.
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
        .map(|fd| fd.to_string())
        .collect();
    report(dir, "fds", &open.join(" "));
    report(dir, "leader.pid", &std::process::id().to_string());
    report(dir, "ready", "");
    sleep_forever()
}
