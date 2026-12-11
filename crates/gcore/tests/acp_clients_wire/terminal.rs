//! ACP terminals own their whole process tree: kill, release and client stop reap every
//! descendant, a live one or one its leader left behind, while the wire replies (exit status,
//! spawn-error text) keep their landed shape.

use gobby_core::acp::{AcpCallbacks, AcpClient};
use serde_json::{Value, json};

use crate::fixtures::{Fixture, allow, prompt, response};

fn callbacks() -> AcpCallbacks {
    AcpCallbacks {
        pre_tool: Some(allow()),
        ..AcpCallbacks::default()
    }
}

/// The failed-create dialogue, with the terminal's command and arguments replaced.
fn failed_create(fixture: &Fixture, command: &str, args: &Value) {
    let mut script = fixture.expected.clone();
    let create = script["lines"]
        .as_array_mut()
        .expect("fixture dialogue")
        .iter_mut()
        .find(|line| line["json"]["method"] == "terminal/create")
        .expect("terminal create");
    create["json"]["params"]["command"] = json!(command);
    create["json"]["params"]["args"] = args.clone();
    create["json"]["params"]["cwd"] = json!("@ROOT@/work");
    fixture.write_script(&script);
}

/// The terminal/create error reply after one prompt over `fixture`'s current script.
async fn create_error(fixture: &Fixture) -> Value {
    let mut client = AcpClient::start(fixture.options(), callbacks())
        .await
        .expect("start ACP");
    let events = prompt(&mut client).await;
    client.stop().await;
    events.expect("finish ACP prompt");
    response(&fixture.capture(), 101)["error"].clone()
}

#[cfg(unix)]
mod tree {
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    use super::*;
    use crate::supervision::alive;

    /// A leader that starts one descendant on null stdio in the leader's process group, records
    /// both pids, and runs while the fixture's `hold` marker exists, as does the descendant, so
    /// nothing outlives the fixture. Given `leave`, the leader exits once it has recorded them.
    // test-quality: allow SLEEP_IN_TEST -- the terminal tree must stay alive until it is reaped
    const TREE: &str = "import os, pathlib, subprocess, sys, time\n\
        held = lambda: pathlib.Path('hold').exists()\n\
        child = subprocess.Popen([sys.executable, '-c', \"import pathlib, time\\nwhile pathlib.Path('hold').exists(): time.sleep(0.05)\"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n\
        pathlib.Path('tree.tmp').write_text(f'{os.getpid()} {child.pid}')\n\
        os.replace('tree.tmp', 'tree.pids')\n\
        while held() and sys.argv[1:] != ['leave']: time.sleep(0.05)\n";

    const KILL: i64 = 104;
    const RELEASE: i64 = 105;

    /// The lifecycle dialogue running [`TREE`], keeping only the terminal requests (and their
    /// replies) whose ids are in `keep`, with `extra` requests added after the last kept reply.
    fn lifecycle(fixture: &Fixture, leave: bool, keep: &[i64], extra: &[(i64, &str)]) {
        let mut script = fixture.expected.clone();
        let dialogue = script["lines"].as_array_mut().expect("fixture dialogue");
        dialogue.retain(|line| {
            let id = line["json"]["id"].as_i64().unwrap_or(0);
            id < 101 || keep.contains(&id)
        });
        let create = dialogue
            .iter_mut()
            .find(|line| line["json"]["method"] == "terminal/create")
            .expect("terminal create");
        create["json"]["params"]["args"] = if leave {
            json!(["-c", TREE, "leave"])
        } else {
            json!(["-c", TREE])
        };
        let last = keep.last().expect("kept requests");
        let at = dialogue
            .iter()
            .position(|line| line["dir"] == "stdin" && line["json"]["id"] == *last)
            .expect("last kept reply")
            + 1;
        let additions: Vec<Value> = extra
            .iter()
            .flat_map(|(id, method)| {
                [
                    json!({"dir":"stdout","json":{"jsonrpc":"2.0","id":id,"method":method,
                        "params":{"sessionId":"session-1","terminalId":"term_@1@"}}}),
                    json!({"dir":"stdin","json":{"jsonrpc":"2.0","id":id,"result":null}}),
                ]
            })
            .collect();
        dialogue.splice(at..at, additions);
        fixture.write_script(&script);
    }

    /// The leader and descendant pids, once the leader has recorded them.
    async fn recorded(cwd: &Path) -> Vec<i32> {
        let path = cwd.join("tree.pids");
        tokio::time::timeout(Duration::from_secs(20), async {
            while !path.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the terminal never recorded its tree");
        fs::read_to_string(path)
            .expect("read tree pids")
            .split_whitespace()
            .map(|pid| pid.parse().expect("tree pid"))
            .collect()
    }

    async fn gone(pids: &[i32]) -> bool {
        tokio::time::timeout(Duration::from_secs(20), async {
            while pids.iter().any(|&pid| alive(pid)) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }

    struct Run {
        /// Whether the whole tree was gone after the dialogue's own kill or release, or else
        /// after the client stopped.
        reaped: bool,
        capture: Value,
    }

    /// Runs the dialogue; a live tree's wait for exit (102) times out after two seconds, so a
    /// kill or release that follows it finds the tree recorded.
    async fn run(leave: bool, keep: &[i64], extra: &[(i64, &str)]) -> Run {
        let in_dialogue = keep.contains(&KILL) || keep.contains(&RELEASE);
        observe(leave, keep, extra, in_dialogue).await
    }

    /// [`run`], judging the reap before the client stops when `before_stop` is set.
    async fn observe(leave: bool, keep: &[i64], extra: &[(i64, &str)], before_stop: bool) -> Run {
        let fixture = Fixture::new("grok_terminal_lifecycle");
        fs::write(fixture.cwd.join("hold"), b"").expect("tree hold marker");
        lifecycle(&fixture, leave, keep, extra);
        let mut options = fixture.options();
        if !leave {
            options.request_timeout = Duration::from_secs(2);
        }
        let mut client = AcpClient::start(options, callbacks())
            .await
            .expect("start ACP");
        let events = prompt(&mut client).await;
        let tree = recorded(&fixture.cwd).await;
        let early = before_stop && gone(&tree).await;
        client.stop().await;
        events.expect("finish ACP prompt");
        let reaped = if before_stop {
            early
        } else {
            gone(&tree).await
        };
        Run {
            reaped,
            capture: fixture.capture(),
        }
    }

    #[tokio::test]
    async fn stop_reaps_the_whole_tree_of_a_live_terminal() {
        let run = run(false, &[101], &[]).await;
        assert!(run.reaped, "client stop left part of a live tree running");
    }

    #[tokio::test]
    async fn kill_reaps_the_whole_tree_and_reports_the_kill_signal() {
        let run = run(false, &[101, 102, KILL], &[(106, "terminal/output")]).await;
        assert!(run.reaped, "terminal/kill left part of a live tree running");
        assert_eq!(response(&run.capture, 102)["error"]["code"], -32000);
        assert_eq!(
            response(&run.capture, 106)["result"]["exitStatus"],
            json!({"exitCode": null, "signal": "SIGKILL"})
        );
    }

    #[tokio::test]
    async fn release_reaps_the_whole_tree_of_a_live_terminal() {
        let run = run(false, &[101, 102, RELEASE], &[]).await;
        assert!(
            run.reaped,
            "terminal/release left part of a live tree running"
        );
    }

    #[tokio::test]
    async fn wait_reports_the_leader_and_stop_reaps_what_it_left() {
        let run = run(true, &[101, 102, 103], &[]).await;
        assert_eq!(
            response(&run.capture, 102)["result"],
            json!({"exitCode": 0, "signal": null})
        );
        assert_eq!(
            response(&run.capture, 103)["result"]["exitStatus"],
            json!({"exitCode": 0, "signal": null})
        );
        assert!(
            run.reaped,
            "client stop left the leader's descendant running"
        );
    }

    #[tokio::test]
    async fn kill_reaps_what_an_exited_leader_left() {
        let run = run(true, &[101, 102, KILL], &[]).await;
        assert!(
            run.reaped,
            "terminal/kill left the leader's descendant running"
        );
    }

    #[tokio::test]
    async fn release_reaps_what_an_exited_leader_left() {
        let run = run(true, &[101, 102, RELEASE], &[]).await;
        assert!(
            run.reaped,
            "terminal/release left the leader's descendant running"
        );
    }

    /// One containment model (ruling 420de903): a process the command backgrounds ends when
    /// the command exits, with no kill, release or stop.
    #[tokio::test]
    async fn leader_exit_ends_what_it_backgrounded() {
        let run = observe(true, &[101, 102], &[], true).await;
        assert_eq!(
            response(&run.capture, 102)["result"],
            json!({"exitCode": 0, "signal": null})
        );
        assert!(
            run.reaped,
            "the leader's exit left its backgrounded descendant running"
        );
    }

    #[tokio::test]
    async fn spawn_failures_keep_the_python_error_text() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new("grok_terminal_refuses_relative_cwd");
        let inert = fixture.cwd.join("not-executable");
        fs::write(&inert, "#!/bin/sh\n").expect("inert program");
        fs::set_permissions(&inert, fs::Permissions::from_mode(0o644)).expect("inert mode");
        for (name, expected) in [
            (
                "missing-program",
                "[Errno 2] No such file or directory: '@ROOT@/work/missing-program'",
            ),
            (
                "not-executable",
                "[Errno 13] Permission denied: '@ROOT@/work/not-executable'",
            ),
        ] {
            let program = fixture.cwd.join(name);
            failed_create(&fixture, program.to_str().expect("program"), &json!([]));
            let error = create_error(&fixture).await;
            assert_eq!(error["code"], -32000, "{name}");
            assert_eq!(error["message"], expected, "{name}");
        }
    }
}

/// A NUL in an argument or an env value keeps std's own refusal text, which carries no OS
/// error number.
#[tokio::test]
async fn nul_in_terminal_inputs_keeps_the_std_error_text() {
    let fixture = Fixture::new("grok_terminal_refuses_relative_cwd");
    let mut script = fixture.expected.clone();
    for (args, env) in [
        (json!(["-c", "pass", "nul\u{0}byte"]), Value::Null),
        (
            json!(["-c", "pass"]),
            json!({"FIXTURE_VALUE": "nul\u{0}byte"}),
        ),
    ] {
        let create = script["lines"]
            .as_array_mut()
            .expect("fixture dialogue")
            .iter_mut()
            .find(|line| line["json"]["method"] == "terminal/create")
            .expect("terminal create");
        create["json"]["params"]["args"] = args;
        create["json"]["params"]["env"] = env;
        create["json"]["params"]["cwd"] = json!("@ROOT@/work");
        fixture.write_script(&script);
        let error = create_error(&fixture).await;
        assert_eq!(error["code"], -32000);
        assert_eq!(error["message"], "nul byte found in provided data");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_batch_rejects_an_argument_with_a_line_break() {
    let fixture = Fixture::new("grok_terminal_refuses_relative_cwd");
    let script = fixture.cwd.join("inert-fixture.cmd");
    std::fs::write(&script, "@exit /b 0\r\n").expect("inert batch file");
    let argument = "first line\nsecond line";
    let native = std::process::Command::new(&script)
        .arg(argument)
        .spawn()
        .expect_err("std refuses the argument");
    assert_eq!(native.kind(), std::io::ErrorKind::InvalidInput);

    failed_create(
        &fixture,
        script.to_str().expect("script"),
        &json!([argument]),
    );
    let error = create_error(&fixture).await;
    assert_eq!(error["code"], -32000);
    assert_eq!(error["message"], native.to_string());
}
