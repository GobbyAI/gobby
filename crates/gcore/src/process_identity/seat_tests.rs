//! Rows for the seat walk (plan 5147/5148 section 5). Hub-free: each fake row reads an injected
//! process table; the real rows walk this test's own process and its children.

use std::cell::Cell;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::process::{Child, Command};

#[cfg(unix)]
use super::process_descends_from;
use super::process_descends_from_with;
use crate::process_identity::ProcessInfo;
#[cfg(unix)]
use crate::process_identity::process_info;
#[cfg(unix)]
use crate::process_identity::table;

const SEAT: u32 = 10;
const MIDDLE: u32 = 20;
const SENDER: u32 = 30;
const SEAT_START: f64 = 1_766_998_000.0;
const MIDDLE_START: f64 = 1_766_998_100.0;
const SENDER_START: f64 = 1_766_998_200.0;

/// One row of a fake process table: parent, name, arguments and start time.
#[derive(Clone)]
struct Row {
    parent: Option<u32>,
    name: &'static str,
    argv: Option<Vec<String>>,
    start: Option<f64>,
}

fn row(parent: Option<u32>, name: &'static str, start: f64) -> Row {
    Row {
        parent,
        name,
        argv: Some(vec![name.to_owned()]),
        start: Some(start),
    }
}

/// The chain `SENDER -> MIDDLE -> SEAT -> 1`, every process an ordinary shell.
fn chain() -> BTreeMap<u32, Row> {
    BTreeMap::from([
        (1, row(None, "launchd", 1.0)),
        (SEAT, row(Some(1), "zsh", SEAT_START)),
        (MIDDLE, row(Some(SEAT), "claude", MIDDLE_START)),
        (SENDER, row(Some(MIDDLE), "ghook", SENDER_START)),
    ])
}

/// The walk over `table`, with the sender's and the seat's recorded start times.
fn walk(table: &BTreeMap<u32, Row>, sender_start: Option<f64>, seat_start: f64) -> bool {
    walk_from(table, SENDER, sender_start, SEAT, seat_start)
}

fn walk_from(
    table: &BTreeMap<u32, Row>,
    sender: u32,
    sender_start: Option<f64>,
    seat: u32,
    seat_start: f64,
) -> bool {
    process_descends_from_with(
        sender,
        sender_start,
        seat,
        seat_start,
        |pid| {
            table.get(&pid).map(|row| ProcessInfo {
                parent: row.parent,
                name: row.name.to_owned(),
                argv: row.argv.clone(),
            })
        },
        |pid| table.get(&pid).and_then(|row| row.start),
    )
}

fn shared_host(parent: Option<u32>, start: f64) -> Row {
    Row {
        parent,
        name: "codex",
        argv: Some(vec![
            "codex".to_owned(),
            "app-server".to_owned(),
            "--managed-daemon".to_owned(),
        ]),
        start: Some(start),
    }
}

/// T1 (FAIL at RED). The seat itself, and every descendant of it, belongs; start times within
/// one second match.
#[test]
fn t1_the_seat_and_its_descendants_belong() {
    let table = chain();
    assert!(walk(&table, Some(SENDER_START), SEAT_START), "a grandchild");
    assert!(
        walk(&table, Some(SENDER_START + 0.9), SEAT_START - 0.9),
        "within one second"
    );
    assert!(
        walk_from(&table, MIDDLE, Some(MIDDLE_START), SEAT, SEAT_START),
        "a child"
    );
    assert!(
        walk_from(&table, SEAT, Some(SEAT_START), SEAT, SEAT_START),
        "the seat itself"
    );
}

/// T1, real (FAIL at RED). This test process is its own seat, and its child descends from it.
#[cfg(unix)]
#[test]
fn t1_a_real_child_descends_from_this_process() -> std::io::Result<()> {
    let own = std::process::id();
    let own_start = table::start_time(own).ok_or_else(|| std::io::Error::other("no start"))?;
    assert!(process_descends_from(own, Some(own_start), own, own_start));

    let mut child = sleeper()?;
    let pid = child.id();
    let started = table::start_time(pid);
    let belongs =
        started.is_some_and(|started| process_descends_from(pid, Some(started), own, own_start));
    reap(&mut child)?;
    assert!(started.is_some(), "the child's start time reads");
    assert!(belongs, "the child descends from this process");
    Ok(())
}

/// T2 (guard). A Codex shared host on the path is refused: between the sender and the seat, and
/// as the seat's own recorded process.
#[test]
fn t2_a_shared_host_on_the_path_is_refused() {
    let mut between = chain();
    between.insert(MIDDLE, shared_host(Some(SEAT), MIDDLE_START));
    assert!(!walk(&between, Some(SENDER_START), SEAT_START), "between");

    let mut seat = chain();
    seat.insert(SEAT, shared_host(Some(1), SEAT_START));
    assert!(!walk(&seat, Some(SENDER_START), SEAT_START), "as the seat");
    assert!(
        !walk_from(&seat, SEAT, Some(SEAT_START), SEAT, SEAT_START),
        "the seat's process is itself the shared host"
    );
}

/// T3 (guard). A `codex` process whose arguments are unreadable or empty is refused.
#[test]
fn t3_codex_with_unreadable_or_empty_arguments_is_refused() {
    for argv in [None, Some(Vec::new())] {
        let mut table = chain();
        table.insert(
            MIDDLE,
            Row {
                parent: Some(SEAT),
                name: "codex",
                argv: argv.clone(),
                start: Some(MIDDLE_START),
            },
        );
        assert!(!walk(&table, Some(SENDER_START), SEAT_START), "{argv:?}");
    }
}

/// T3, real (guard once a zombie reads; FAIL at RED on macOS, where the kernel answers ESRCH for
/// a zombie's start time). A real child that has exited and is not reaped, presented as `codex`,
/// is refused as its own seat.
#[cfg(unix)]
#[test]
fn t3_an_unreaped_child_presented_as_codex_is_refused() -> std::io::Result<()> {
    let mut child = Command::new("true").spawn()?;
    let pid = child.id();
    let exited = wait_for_unreaped_exit(&child);
    let started = table::start_time(pid);
    let belongs = started.is_some_and(|started| {
        process_descends_from_with(
            pid,
            Some(started),
            pid,
            started,
            |at| {
                process_info(at).map(|mut info| {
                    if at == pid {
                        "codex".clone_into(&mut info.name);
                    }
                    info
                })
            },
            table::start_time,
        )
    });
    reap(&mut child)?;
    assert!(exited, "the child exited and is not reaped");
    assert!(started.is_some(), "an unreaped child's start time reads");
    assert!(!belongs);
    Ok(())
}

/// T4 (guard). A reused seat pid, a wrong sender start time, a parent younger than its child
/// and a cycle are each refused.
#[test]
fn t4_reuse_and_cycles_are_refused() {
    let table = chain();
    assert!(
        !walk(&table, Some(SENDER_START), SEAT_START + 5.0),
        "seat pid reused"
    );
    assert!(
        !walk(&table, Some(SENDER_START), SEAT_START + 1.0),
        "one second apart is not a match"
    );
    assert!(
        !walk(&table, Some(SENDER_START - 5.0), SEAT_START),
        "sender start wrong"
    );

    let mut younger = chain();
    younger.insert(MIDDLE, row(Some(SEAT), "claude", SENDER_START + 50.0));
    assert!(
        !walk(&younger, Some(SENDER_START), SEAT_START),
        "parent younger"
    );

    let mut cycle = chain();
    cycle.insert(MIDDLE, row(Some(SENDER), "claude", MIDDLE_START));
    assert!(!walk(&cycle, Some(SENDER_START), SEAT_START), "cycle");
}

/// T4 (guard, gobby#23402). The walk reads a start time again after the process info and
/// refuses if it changed, so a pid reused between the two reads cannot lend its parent.
#[test]
fn t4_a_pid_reused_between_reads_is_refused() {
    let table = chain();
    for reused in [SENDER, MIDDLE, SEAT] {
        let reads = Cell::new(0_u32);
        let belongs = process_descends_from_with(
            SENDER,
            Some(SENDER_START),
            SEAT,
            SEAT_START,
            |pid| {
                table.get(&pid).map(|row| ProcessInfo {
                    parent: row.parent,
                    name: row.name.to_owned(),
                    argv: row.argv.clone(),
                })
            },
            |pid| {
                let start = table.get(&pid).and_then(|row| row.start)?;
                if pid != reused {
                    return Some(start);
                }
                // The first read of `reused` sees the old process; every later one a new one.
                reads.set(reads.get() + 1);
                Some(if reads.get() == 1 {
                    start
                } else {
                    start + 100.0
                })
            },
        );
        assert!(!belongs, "pid {reused} reused between reads");
    }
}

/// T9 (guard). A process on the path whose parent, name or start time cannot be read is
/// refused, including the seat's own process and a sender that is gone.
#[test]
fn t9_an_unreadable_process_on_the_path_is_refused() {
    for gone in [SENDER, MIDDLE, SEAT] {
        let mut table = chain();
        table.remove(&gone);
        assert!(
            !walk(&table, Some(SENDER_START), SEAT_START),
            "pid {gone} gone"
        );
    }
    for unstarted in [SENDER, MIDDLE, SEAT] {
        let mut table = chain();
        if let Some(row) = table.get_mut(&unstarted) {
            row.start = None;
        }
        assert!(
            !walk(&table, Some(SENDER_START), SEAT_START),
            "pid {unstarted} has no start time"
        );
    }
    let mut orphan = chain();
    if let Some(row) = orphan.get_mut(&MIDDLE) {
        row.parent = None;
    }
    assert!(
        !walk(&orphan, Some(SENDER_START), SEAT_START),
        "a process with no parent is not the end of the tree"
    );
}

/// T12 (FAIL at RED). A sender with no recorded start time is accepted, and walked.
#[test]
fn t12_a_sender_without_a_start_time_is_walked() {
    assert!(walk(&chain(), None, SEAT_START));
}

/// T13 (guard). A seat start time that is NaN or infinite is refused.
#[test]
fn t13_a_seat_start_time_that_is_not_finite_is_refused() {
    for seat_start in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(
            !walk(&chain(), Some(SENDER_START), seat_start),
            "{seat_start}"
        );
    }
}

/// T16 (FAIL at RED). A process that is not `codex` and has unreadable arguments is walked
/// through, and so is a `codex` process whose arguments read without the shared-host flag.
#[test]
fn t16_unreadable_arguments_of_another_process_are_walked() {
    let mut table = chain();
    if let Some(row) = table.get_mut(&MIDDLE) {
        row.argv = None;
    }
    assert!(
        walk(&table, Some(SENDER_START), SEAT_START),
        "unreadable claude"
    );

    let mut seat_codex = chain();
    seat_codex.insert(
        MIDDLE,
        Row {
            parent: Some(SEAT),
            name: "codex",
            argv: Some(vec!["codex".to_owned(), "--yolo".to_owned()]),
            start: Some(MIDDLE_START),
        },
    );
    assert!(
        walk(&seat_codex, Some(SENDER_START), SEAT_START),
        "a seat's codex"
    );
}

/// T17 (FAIL at RED: on macOS at the start-time read, elsewhere at `belongs`). A real child that
/// has exited and is not reaped belongs to itself as its own seat, as Python's walk answers for it.
#[cfg(unix)]
#[test]
fn t17_an_unreaped_child_is_its_own_seat() -> std::io::Result<()> {
    let mut child = Command::new("true").spawn()?;
    let pid = child.id();
    let exited = wait_for_unreaped_exit(&child);
    let started = table::start_time(pid);
    let belongs =
        started.is_some_and(|started| process_descends_from(pid, Some(started), pid, started));
    reap(&mut child)?;
    assert!(exited, "the child exited and is not reaped");
    assert!(started.is_some(), "an unreaped child's start time reads");
    assert!(belongs);
    Ok(())
}

#[cfg(unix)]
fn sleeper() -> std::io::Result<Child> {
    Command::new("sleep").arg("30").spawn()
}

/// Ends `child` and reaps it.
#[cfg(unix)]
fn reap(child: &mut Child) -> std::io::Result<()> {
    if child.try_wait()?.is_none() {
        child.kill()?;
    }
    child.wait().map(drop)
}

/// Waits for `child` to exit and leaves it unreaped. `WNOWAIT` reports the exit without reaping,
/// so the child stays a zombie, and the proof does not rest on the process table under test.
#[cfg(unix)]
fn wait_for_unreaped_exit(child: &Child) -> bool {
    loop {
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `info` is a writable siginfo_t, and the pid is this test's own unreaped child.
        let answer = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if answer == 0 {
            return true;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}
