//! One environment variable of another process, compared without its value leaving here.

use super::table::{EnvironmentMatch, settled_match};
use super::{
    environ_block_match, environ_block_value, procargs_environment_match,
    procargs_environment_value,
};

const NAME: &str = "GOBBY_SESSION_ID";
const WANTED: &str = "session-one";

/// A `KERN_PROCARGS2` buffer of two arguments followed by `strings`.
fn procargs(strings: &[u8]) -> Vec<u8> {
    let mut buffer = 2_i32.to_ne_bytes().to_vec();
    buffer.extend_from_slice(b"/usr/local/bin/agent\0\0\0agent\0run\0");
    buffer.extend_from_slice(strings);
    buffer
}

#[test]
fn a_procargs_environment_answers_for_the_whole_name_and_value() {
    for (strings, expected) in [
        (
            &b"PATH=/bin\0GOBBY_SESSION_ID=session-one\0\0"[..],
            EnvironmentMatch::Match,
        ),
        (
            b"GOBBY_SESSION_ID=session-two\0\0",
            EnvironmentMatch::Different,
        ),
        (
            b"GOBBY_SESSION_ID=session-one-more\0\0",
            EnvironmentMatch::Different,
        ),
        (
            b"GOBBY_SESSION_ID_OLD=session-one\0\0",
            EnvironmentMatch::Different,
        ),
        (
            b"OLD_GOBBY_SESSION_ID=session-one\0\0",
            EnvironmentMatch::Different,
        ),
        (b"PATH=/bin\0\0", EnvironmentMatch::Different),
        // The value keeps every `=` after the first.
        (
            b"GOBBY_SESSION_ID=session-one=\0\0",
            EnvironmentMatch::Different,
        ),
    ] {
        assert_eq!(
            procargs_environment_match(&procargs(strings), NAME, WANTED),
            expected,
            "{}",
            String::from_utf8_lossy(strings)
        );
    }
}

/// macOS can hand over a protected process's arguments and leave its environment out. A
/// caller that read that as "not set" would end a healthy run.
#[test]
fn readable_arguments_with_an_empty_environment_are_unreadable() {
    for strings in [&b""[..], b"\0", b"\0\0\0"] {
        assert_eq!(
            procargs_environment_match(&procargs(strings), NAME, WANTED),
            EnvironmentMatch::Unreadable,
            "{strings:?}"
        );
    }
    assert_eq!(
        environ_block_match(b"", NAME, WANTED),
        EnvironmentMatch::Unreadable
    );
}

/// The kernel's own strings follow the environment, so a hit among them is no match.
#[test]
fn a_hit_after_the_empty_string_is_not_the_environment() {
    assert_eq!(
        procargs_environment_match(
            &procargs(b"PATH=/bin\0\0GOBBY_SESSION_ID=session-one\0\0"),
            NAME,
            WANTED
        ),
        EnvironmentMatch::Different
    );
}

#[test]
fn a_buffer_cut_short_is_unreadable() {
    let whole = procargs(b"PATH=/bin\0GOBBY_SESSION_ID=session-one\0\0");
    let entry = whole.len() - "GOBBY_SESSION_ID=session-one\0\0".len();
    // In the argument count, an argument, between two variables, in the variable, and before
    // the variable's own NUL.
    for length in [0, 3, 30, entry, entry + 5, whole.len() - 2] {
        assert_eq!(
            procargs_environment_match(&whole[..length], NAME, WANTED),
            EnvironmentMatch::Unreadable,
            "cut at {length}"
        );
    }
    assert_eq!(
        environ_block_match(b"PATH=/bin\0GOBBY_SESSION_ID=sess", NAME, WANTED),
        EnvironmentMatch::Unreadable
    );
}

#[test]
fn an_environ_block_answers_for_the_whole_name_and_value() {
    for (block, expected) in [
        (
            &b"PATH=/bin\0GOBBY_SESSION_ID=session-one\0"[..],
            EnvironmentMatch::Match,
        ),
        (
            b"GOBBY_SESSION_ID=session-two\0",
            EnvironmentMatch::Different,
        ),
        (
            b"GOBBY_SESSION_ID_OLD=session-one\0",
            EnvironmentMatch::Different,
        ),
        (b"PATH=/bin\0", EnvironmentMatch::Different),
    ] {
        assert_eq!(
            environ_block_match(block, NAME, WANTED),
            expected,
            "{}",
            String::from_utf8_lossy(block)
        );
    }
}

/// Bytes are compared, so a value that is not UTF-8 cannot turn into the wanted text.
#[test]
fn a_value_that_is_not_text_is_compared_as_bytes() {
    let block = b"GOBBY_SESSION_ID=\xff\0";
    assert_eq!(
        environ_block_match(block, NAME, "\u{fffd}"),
        EnvironmentMatch::Different
    );
}

#[test]
fn a_read_counts_only_while_one_live_process_held_the_pid() {
    use EnvironmentMatch::{Different, Gone, Match, Unreadable};

    for read in [Match, Different, Unreadable] {
        assert_eq!(settled_match(Some(10.0), read, Some(10.0), true), read);
        // The pid changed hands, or its start time could not be read.
        for (before, after) in [
            (Some(10.0), Some(11.0)),
            (None, Some(10.0)),
            (Some(10.0), None),
            (None, None),
        ] {
            assert_eq!(settled_match(before, read, after, true), Unreadable);
        }
        assert_eq!(settled_match(Some(10.0), read, None, false), Gone);
    }
}

#[test]
fn an_identity_value_is_read_only_from_a_whole_environment() {
    const PANE: &str = "GOBBY_PANE_REF";
    for (strings, expected) in [
        (
            &b"PATH=/bin\0GOBBY_PANE_REF=pane-1\0\0"[..],
            Some(Some("pane-1")),
        ),
        // psutil's environ() is a dict, so a repeated name keeps its last value.
        (
            b"GOBBY_PANE_REF=old\0GOBBY_PANE_REF=new\0\0",
            Some(Some("new")),
        ),
        (b"GOBBY_PANE_REF_OLD=pane-1\0\0", Some(None)),
        (b"PATH=/bin\0\0", Some(None)),
        (b"", None),
        (b"GOBBY_PANE_REF=pane-1\0", None),
    ] {
        let label = String::from_utf8_lossy(strings);
        let expected = expected.map(|value| value.map(str::to_owned));
        assert_eq!(
            procargs_environment_value(&procargs(strings), PANE),
            expected,
            "{label}"
        );
    }
    assert_eq!(
        environ_block_value(b"PATH=/bin\0GOBBY_PANE_REF=pane-1\0", PANE),
        Some(Some("pane-1".to_owned()))
    );
    assert_eq!(environ_block_value(b"PATH=/bin\0", PANE), Some(None));
    assert_eq!(environ_block_value(b"", PANE), None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn only_an_identity_variable_leaves_the_process_table() {
    use super::table::{EnvironmentValue, identity_variable};

    let own = std::process::id();
    assert_eq!(identity_variable(own, "PATH"), EnvironmentValue::Unreadable);
    for name in ["GOBBY_PANE_REF", "GOBBY_TERMINAL_ID"] {
        let expected = std::env::var(name).map_or(EnvironmentValue::Unset, EnvironmentValue::Set);
        assert_eq!(identity_variable(own, name), expected, "{name}");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod live {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};

    use super::super::table::{EnvironmentMatch, environment_match};
    use super::{NAME, WANTED};

    const FIXTURE: &str = "GOBBY_TEST_ENVIRONMENT_CHILD";
    const READY: &str = "environment-fixture-ready";
    const SECRET_NAME: &str = "SYNTHETIC_API_KEY";
    const SECRET: &str = "synthetic-secret-marker";

    /// This test binary again, holding the variable and a secret until its stdin closes.
    fn child() -> Child {
        let (_, module) = module_path!()
            .split_once("::")
            .expect("libtest module path");
        let test =
            format!("{module}::a_childs_variable_is_matched_and_then_the_child_reads_as_gone");
        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &test, "--nocapture"])
            .env(FIXTURE, "1")
            .env(NAME, WANTED)
            .env(SECRET_NAME, SECRET)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the fixture child");
        let ready = BufReader::new(child.stdout.take().expect("fixture stdout"))
            .lines()
            .map_while(Result::ok)
            .any(|line| line.ends_with(READY));
        assert!(ready, "the fixture child is up");
        child
    }

    #[test]
    fn a_childs_variable_is_matched_and_then_the_child_reads_as_gone() {
        if std::env::var_os(FIXTURE).is_some() {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{READY}").expect("signal readiness");
            stdout.flush().expect("flush readiness");
            drop(stdout);
            std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())
                .expect("wait for the parent");
            return;
        }
        let mut child = child();
        let pid = child.id();

        let matched = environment_match(pid, NAME, WANTED);
        let other = environment_match(pid, NAME, "session-two");
        let unset = environment_match(pid, "GOBBY_TEST_UNSET", WANTED);
        let secret = environment_match(pid, SECRET_NAME, WANTED);
        drop(child.stdin.take());
        child.wait().expect("reap the fixture child");
        let gone = environment_match(pid, NAME, WANTED);

        assert_eq!(
            (matched, other, unset, secret, gone),
            (
                EnvironmentMatch::Match,
                EnvironmentMatch::Different,
                EnvironmentMatch::Different,
                EnvironmentMatch::Different,
                EnvironmentMatch::Gone,
            )
        );
        let answers = format!("{:?}", (matched, other, unset, secret, gone));
        assert!(!answers.contains(SECRET), "{answers}");
    }

    /// An exited child that its parent has not reaped still holds its pid.
    #[test]
    fn an_unreaped_child_is_gone() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", ":"])
            .env(NAME, WANTED)
            .spawn()
            .expect("start the child");
        let pid = child.id();
        // SAFETY: siginfo_t is plain data, so all zeroes is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is writable, and the id is this process's own unreaped child.
        let waited =
            unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
        let answer = environment_match(pid, NAME, WANTED);
        child.wait().expect("reap the child");

        assert_eq!((waited, answer), (0, EnvironmentMatch::Gone));
    }

    /// The system's own programs are the ones whose environment macOS withholds. Whether it
    /// does or not, a variable that is set is never answered as different.
    #[test]
    fn a_system_program_holding_the_variable_is_never_different() {
        let mut child = Command::new("/bin/cat")
            .env(NAME, WANTED)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the system program");
        // An echoed line proves the exec finished, so the buffer is the program's own.
        let mut stdin = child.stdin.take().expect("program stdin");
        writeln!(stdin, "{READY}").expect("write a line");
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("program stdout"))
            .read_line(&mut line)
            .expect("read the line back");
        let answer = environment_match(child.id(), NAME, WANTED);
        drop(stdin);
        child.wait().expect("reap the system program");

        assert_eq!(line.trim_end(), READY);
        assert!(
            matches!(
                answer,
                EnvironmentMatch::Match | EnvironmentMatch::Unreadable
            ),
            "{answer:?}"
        );
    }
}
