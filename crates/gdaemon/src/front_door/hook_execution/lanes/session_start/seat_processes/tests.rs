//! The capture over a fixed process table: name, birth, arguments and parent by pid.

use std::collections::HashMap;

use super::*;

const SHELL: u32 = 10;
const SEAT: u32 = 42;
const OTHER: u32 = 43;
const CWD: &str = "/fixture/seat";
const OWN_UID: u32 = 501;

struct Entry {
    name: &'static str,
    born: f64,
    argv: &'static [&'static str],
    /// Empty when it cannot be read.
    cwd: &'static str,
    parent: u32,
    /// Whether the full facts can be read.
    readable: bool,
    alive: bool,
    /// Whether another process takes the pid before the full facts are read.
    reused: bool,
    /// The user it runs as, or `None` when that cannot be read.
    uid: Option<u32>,
}

fn entry(name: &'static str, born: f64, parent: u32) -> Entry {
    Entry {
        name,
        born,
        argv: &["codex"],
        cwd: CWD,
        parent,
        readable: true,
        alive: true,
        reused: false,
        uid: Some(OWN_UID),
    }
}

/// A shell and the one seat TUI it launched, plus or replaced by `others`.
fn table<const N: usize>(others: [(u32, Entry); N]) -> HashMap<u32, Entry> {
    let mut table = HashMap::from([
        (SHELL, entry("zsh", 100.0, INIT)),
        (SEAT, entry(CODEX, 900.0, SHELL)),
    ]);
    table.extend(others);
    table
}

fn pids(table: &HashMap<u32, Entry>) -> Vec<u32> {
    let mut pids: Vec<u32> = table.keys().copied().collect();
    pids.sort_unstable();
    pids
}

fn birth(table: &HashMap<u32, Entry>, pid: u32) -> Option<ProcessBirthIdentity> {
    table.get(&pid).map(|entry| ProcessBirthIdentity {
        name: entry.name.into(),
        created_at: entry.born,
    })
}

fn facts(table: &HashMap<u32, Entry>, pid: u32) -> Option<ProcessFacts> {
    let entry = table.get(&pid).filter(|entry| entry.readable)?;
    let mut birth = birth(table, pid)?;
    if entry.reused {
        birth.created_at += 1.0;
    }
    Some(ProcessFacts {
        birth,
        argv: entry.argv.iter().map(|&argument| argument.into()).collect(),
        cwd: entry.cwd.into(),
        parent_pid: entry.parent,
    })
}

fn alive(table: &HashMap<u32, Entry>, pid: u32) -> bool {
    table.get(&pid).is_some_and(|entry| entry.alive)
}

fn directory(table: &HashMap<u32, Entry>, pid: u32) -> Option<PathBuf> {
    let entry = table.get(&pid).filter(|entry| !entry.cwd.is_empty())?;
    Some(PathBuf::from(entry.cwd))
}

/// Each captured pid and whether Codex launched it, or why no seat is proved.
fn capture(table: &HashMap<u32, Entry>) -> Result<Vec<(u32, bool)>, &'static str> {
    let found = codex_processes(
        Path::new(CWD),
        pids(table),
        |pid| birth(table, pid),
        |pid| facts(table, pid),
        |pid| alive(table, pid),
        |pid| directory(table, pid),
    )?;
    Ok(found
        .iter()
        .map(|process| (process.pid, process.codex_parent))
        .collect())
}

/// Each reported pid, its arguments when they could be read, and whether the daemon's own user
/// runs it.
type Reported = (u32, Option<Vec<String>>, Option<bool>);

fn reported(table: &HashMap<u32, Entry>) -> Option<Vec<Reported>> {
    let found = thread_processes(
        pids(table),
        |pid| birth(table, pid),
        |pid| facts(table, pid),
        |pid| alive(table, pid),
        |pid| directory(table, pid),
        |pid| table.get(&pid)?.uid,
        OWN_UID,
    )?;
    Some(
        found
            .into_iter()
            .map(|process| (process.seat.pid, process.argv, process.own_user))
            .collect(),
    )
}

/// The one seat TUI of every table, as the thread reader reports it.
fn seat() -> Reported {
    (SEAT, Some(vec!["codex".into()]), Some(true))
}

/// The parent is readable and proven to be no Codex process, so the seat is accepted.
#[test]
fn the_shell_launched_seat_is_captured_without_a_codex_parent() {
    assert_eq!(capture(&table([])), Ok(vec![(SEAT, false)]));
}

#[test]
fn an_orphaned_seat_has_no_codex_parent() {
    let table = table([(SEAT, entry(CODEX, 900.0, INIT))]);
    assert_eq!(capture(&table), Ok(vec![(SEAT, false)]));
}

#[test]
fn a_helper_is_marked_and_the_shared_host_is_left_out() {
    let host = Entry {
        argv: &["codex", "app-server", "--managed-daemon"],
        ..entry(CODEX, 905.0, SHELL)
    };
    let table = table([(OTHER, entry(CODEX, 901.0, SEAT)), (44, host)]);
    assert_eq!(capture(&table), Ok(vec![(SEAT, false), (OTHER, true)]));
}

#[test]
fn a_second_seat_is_captured_so_the_search_sees_the_ambiguity() {
    let table = table([(OTHER, entry(CODEX, 902.0, SHELL))]);
    assert_eq!(capture(&table), Ok(vec![(SEAT, false), (OTHER, false)]));
}

#[test]
fn a_codex_process_that_ended_mid_scan_is_skipped() {
    let ended = Entry {
        readable: false,
        alive: false,
        ..entry(CODEX, 902.0, SHELL)
    };
    assert_eq!(capture(&table([(OTHER, ended)])), Ok(vec![(SEAT, false)]));
}

#[test]
fn an_unreadable_codex_process_that_could_be_a_seat_refuses_the_capture() {
    for cwd in [CWD, ""] {
        let hidden = Entry {
            readable: false,
            cwd,
            ..entry(CODEX, 902.0, SHELL)
        };
        assert_eq!(capture(&table([(OTHER, hidden)])), Err(HIDDEN_PROCESS));
    }
}

#[test]
fn an_unreadable_codex_process_in_another_directory_is_skipped() {
    let hidden = Entry {
        readable: false,
        cwd: "/fixture/elsewhere",
        ..entry(CODEX, 902.0, SHELL)
    };
    assert_eq!(capture(&table([(OTHER, hidden)])), Ok(vec![(SEAT, false)]));
}

#[test]
fn a_pid_reused_between_the_reads_refuses_the_capture() {
    let reused = Entry {
        reused: true,
        ..entry(CODEX, 900.0, SHELL)
    };
    assert_eq!(capture(&table([(SEAT, reused)])), Err(REUSED_PID));
}

#[test]
fn an_unreadable_parent_in_another_directory_does_not_refuse_the_seat() {
    let elsewhere = Entry {
        cwd: "/fixture/elsewhere",
        ..entry(CODEX, 902.0, 77)
    };
    let table = table([(OTHER, elsewhere)]);
    assert_eq!(capture(&table), Ok(vec![(SEAT, false), (OTHER, true)]));
}

/// A terminal that launches Codex directly makes root's `login` the parent, which this user
/// cannot read on macOS.
#[test]
fn a_seat_whose_parent_is_unreadable_refuses_the_capture() {
    let direct = entry(CODEX, 900.0, 77);
    assert_eq!(capture(&table([(SEAT, direct)])), Err(HIDDEN_PARENT));
}

#[test]
fn a_seat_older_than_its_parent_refuses_the_capture() {
    // The shell was born at 100.
    let recycled = entry(CODEX, 50.0, SHELL);
    assert_eq!(capture(&table([(SEAT, recycled)])), Err(REUSED_PARENT));
}

#[test]
fn a_thread_reader_reports_an_unreadable_codex_process_in_another_directory() {
    let hidden = Entry {
        readable: false,
        cwd: "/fixture/elsewhere",
        ..entry(CODEX, 902.0, SHELL)
    };
    assert_eq!(
        reported(&table([(OTHER, hidden)])),
        Some(vec![seat(), (OTHER, None, Some(true))])
    );
}

/// An unread user is unknown: taken for another user, a hidden second TUI would not refuse.
#[test]
fn a_thread_reader_never_guesses_the_user_of_a_process() {
    for (uid, own_user) in [(None, None), (Some(OWN_UID + 1), Some(false))] {
        let hidden = Entry {
            readable: false,
            uid,
            ..entry(CODEX, 902.0, SHELL)
        };
        assert_eq!(
            reported(&table([(OTHER, hidden)])),
            Some(vec![seat(), (OTHER, None, own_user)]),
            "uid {uid:?}"
        );
    }
}

/// A process that exits during the read is no second TUI, so it must not refuse a good seat.
#[test]
fn a_thread_reader_drops_an_unreadable_process_that_has_exited() {
    for (readable, uid) in [(false, Some(OWN_UID)), (true, None)] {
        let ended = Entry {
            readable,
            uid,
            alive: false,
            ..entry(CODEX, 902.0, SHELL)
        };
        assert_eq!(
            reported(&table([(OTHER, ended)])),
            Some(vec![seat()]),
            "facts readable: {readable}, uid {uid:?}"
        );
    }
}

/// With no known parent a process may be a TUI or a helper, so it is reported as unread.
#[test]
fn a_thread_reader_never_guesses_a_parent() {
    let reused = (SHELL + 1, entry("zsh", 950.0, INIT));
    let orphan = entry(CODEX, 902.0, SHELL + 1);
    assert_eq!(
        reported(&table([reused, (OTHER, orphan)])),
        Some(vec![seat(), (OTHER, None, Some(true))])
    );
    let unread = entry(CODEX, 902.0, SHELL + 1);
    assert_eq!(
        reported(&table([(OTHER, unread)])),
        Some(vec![seat(), (OTHER, None, Some(true))])
    );
}

#[test]
fn a_thread_reader_refuses_a_table_whose_pid_was_reused() {
    let reused = Entry {
        reused: true,
        ..entry(CODEX, 902.0, SHELL)
    };
    assert_eq!(reported(&table([(OTHER, reused)])), None);
}

/// G1 of #27262. Both sides are the real uid: this test's own process, given a Codex birth, reads
/// as the daemon's own user.
#[test]
fn the_real_uid_reader_knows_its_own_process() {
    let own = std::process::id();
    let table = table([(own, entry(CODEX, 902.0, SHELL))]);
    let found = thread_processes(
        vec![own],
        |pid| birth(&table, pid),
        |pid| facts(&table, pid),
        |pid| alive(&table, pid),
        |pid| directory(&table, pid),
        |pid| SystemTable.real_uid(pid),
        SystemTable.own_uid(),
    );
    let users = found.map(|found| {
        found
            .iter()
            .map(|process| (process.seat.pid, process.own_user))
            .collect::<Vec<_>>()
    });
    assert_eq!(users, Some(vec![(own, Some(true))]));
}

#[test]
fn a_thread_reader_reports_the_shared_host() {
    let host = Entry {
        argv: &["codex", "app-server"],
        ..entry(CODEX, 902.0, SHELL)
    };
    let argv = vec!["codex".into(), "app-server".into()];
    assert_eq!(
        reported(&table([(OTHER, host)])),
        Some(vec![seat(), (OTHER, Some(argv), Some(true))])
    );
}
