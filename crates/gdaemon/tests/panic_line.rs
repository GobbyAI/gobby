//! A panic in the daemon leaves the place where it happened, never its message, which can hold
//! what a user wrote. The hook is the process's own, so each row runs in a process of its own.

use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use gobby_daemon::panic_line;

const CHILD: &str = "GOBBY_TEST_PANIC_LINE";
const MARKER: &str = "synthetic-panic-content";

fn fail(place: &str) {
    panic!("{MARKER} {place}");
}

/// Panics in every way the daemon can, before any logging is set up.
fn panic_everywhere() {
    panic_line::install();
    assert!(thread::spawn(|| fail("in a thread")).join().is_err());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .expect("runtime");
    let task = async { tokio::spawn(async { fail("in a task") }).await };
    let ended = runtime.block_on(task).expect_err("the task panicked");
    assert!(ended.is_panic());

    // Another thread writes to standard error for a long time.
    let held = std::io::stderr().lock();
    let (ended, panicked) = mpsc::channel();
    let thread = thread::spawn(move || {
        let _ = ended.send(std::panic::catch_unwind(|| fail("under the lock")).is_err());
    });
    let waited = panicked.recv_timeout(Duration::from_secs(5));
    drop(held);
    thread.join().expect("the thread ends");
    println!("PANICS_COMPLETE waited={}", waited.is_err());
}

#[test]
fn a_panic_leaves_its_place_and_never_its_message() {
    if std::env::var_os(CHILD).is_some() {
        return panic_everywhere();
    }
    let output = Command::new(std::env::current_exe().expect("suite executable"))
        .args([
            "--exact",
            "panic_line::a_panic_leaves_its_place_and_never_its_message",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("RUST_BACKTRACE", "1")
        .output()
        .expect("run the panicking process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let mut wrong = Vec::new();
    if stderr.contains(MARKER) {
        wrong.push("a message was written");
    }
    if !stdout.contains("PANICS_COMPLETE waited=false") {
        wrong.push("a panic waited for standard error");
    }
    let places = stderr
        .lines()
        .filter(|line| line.contains("panic_line.rs:"))
        .count();
    if places != 3 {
        wrong.push("not one line for each panic");
    }
    assert!(wrong.is_empty(), "{wrong:?}\n{stdout}\n{stderr}");
}
