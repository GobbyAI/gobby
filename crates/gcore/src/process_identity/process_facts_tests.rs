use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{process_facts, process_ids};

fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is past the Unix epoch")
        .as_secs_f64()
}

#[test]
fn local_process_facts_include_live_birth_argv_cwd_and_parent() {
    const FIXTURE: &str = "GOBBY_TEST_PROCESS_FACTS_CHILD";
    const READY: &str = "process-facts-fixture-ready";
    if std::env::var_os(FIXTURE).is_some() {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{READY}").expect("fixture signals readiness");
        stdout.flush().expect("readiness is visible to the parent");
        drop(stdout);
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())
            .expect("fixture stdin closes cleanly");
        return;
    }

    let temp = tempfile::tempdir().expect("fixture directory");
    let expected_cwd = temp.path().canonicalize().expect("canonical fixture path");
    let (_, module) = module_path!()
        .split_once("::")
        .expect("libtest module path");
    let test_name = format!("{module}::local_process_facts_include_live_birth_argv_cwd_and_parent");
    let argv = ["--exact", test_name.as_str(), "--nocapture"];
    let before = epoch_seconds();
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args(argv)
        .env(FIXTURE, "1")
        .current_dir(temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start controlled child");
    let pid = child.id();
    let mut output = BufReader::new(child.stdout.take().expect("fixture stdout pipe"));
    let ready = (&mut output)
        .lines()
        .map_while(Result::ok)
        .any(|line| line.ends_with(READY));
    let facts = process_facts(pid);
    let after = epoch_seconds();
    let listed = process_ids().is_some_and(|pids| pids.contains(&pid));
    drop(child.stdin.take());
    let exited = child.wait().expect("reap controlled child").success();

    let observed = facts.map(|facts| {
        (
            !facts.birth.name.is_empty()
                && facts.birth.created_at >= before - 1.0
                && facts.birth.created_at <= after + 1.0,
            facts.argv.iter().skip(1).map(String::as_str).eq(argv),
            facts
                .cwd
                .canonicalize()
                .is_ok_and(|cwd| cwd == expected_cwd),
            facts.parent_pid == std::process::id(),
        )
    });
    assert_eq!(
        (ready, exited, observed, listed),
        (true, true, Some((true, true, true, true)), true)
    );
}
