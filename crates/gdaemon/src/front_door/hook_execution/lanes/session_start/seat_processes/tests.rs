//! The capture over a fixed process table: name, birth, arguments and parent by pid.

use std::collections::HashMap;

use super::*;

const SHELL: u32 = 10;
const SEAT: u32 = 42;
const OTHER: u32 = 43;
const CWD: &str = "/fixture/seat";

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

/// Each captured pid and whether Codex launched it, or why no seat is proved.
fn capture(table: &HashMap<u32, Entry>) -> Result<Vec<(u32, bool)>, &'static str> {
    let birth = |pid: u32| {
        table.get(&pid).map(|entry| ProcessBirthIdentity {
            name: entry.name.into(),
            created_at: entry.born,
        })
    };
    let facts = |pid: u32| {
        let entry = table.get(&pid).filter(|entry| entry.readable)?;
        let mut birth = birth(pid)?;
        if entry.reused {
            birth.created_at += 1.0;
        }
        Some(ProcessFacts {
            birth,
            argv: entry.argv.iter().map(|&argument| argument.into()).collect(),
            cwd: entry.cwd.into(),
            parent_pid: entry.parent,
        })
    };
    let alive = |pid: u32| table.get(&pid).is_some_and(|entry| entry.alive);
    let directory = |pid: u32| {
        let entry = table.get(&pid).filter(|entry| !entry.cwd.is_empty())?;
        Some(PathBuf::from(entry.cwd))
    };
    let mut pids: Vec<u32> = table.keys().copied().collect();
    pids.sort_unstable();
    let found = codex_processes(Path::new(CWD), pids, birth, facts, alive, directory)?;
    Ok(found
        .iter()
        .map(|process| (process.pid, process.codex_parent))
        .collect())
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
