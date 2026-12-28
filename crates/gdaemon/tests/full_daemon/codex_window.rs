//! The live check of the printed one-time code: an isolated daemon, its gterm host, real panes
//! and the real ghook. Only Codex is a stand-in, a signed bash that the kernel names `codex`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::SinkExt;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::run_terminal::{GtermRunHost, RunHost};
use gobby_terminals::control::ControlError;
use gobby_test_support::full_daemon::FullDaemon;
use gobby_test_support::signed_bash::{launch_dir, link_signed_bash};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use uuid::Uuid;

use super::{
    GDAEMON, MACHINE_ID, PROJECT_ID, admission_open, start_daemon, terminal_ws_frame, test_hub,
    wait_for,
};

/// The thread that prompts, and the one the window's command line still names.
const THREAD: &str = "019b5000-0000-7000-8000-00000000000a";
const OTHER_THREAD: &str = "019b5000-0000-7000-8000-00000000000b";
const LINE: &str = "Gobby is linking this window: ";
/// Panes beside the window's own.
const OTHER_PANES: usize = 12;
const STEP: Duration = Duration::from_secs(30);

/// A thread whose codes no pane shows while they are open.
const LOST_THREAD: &str = "019b5000-0000-7000-8000-00000000000c";
/// Shaped like a code, and no thread's.
const WRONG_CODE: &str = "00000000000000000000000000000000";
/// Longer than one search of the panes, which ends after two seconds.
const SEARCHED: Duration = Duration::from_secs(3);
const PEER_LOGS: [&str; 2] = ["errors.log", "daemon_error.log"];

/// The shared host: runs one ghook in the project, as its own child, for each hook the test
/// hands it.
const HOST: &str = r#"
for step in SessionStart:start UserPromptSubmit:first UserPromptSubmit:second \
  SessionStart:lost UserPromptSubmit:wrong UserPromptSubmit:old; do
  name="${step#*:}"
  while [ ! -e "$name.in" ]; do [ -e done ] && exit; /bin/sleep 0.02; done
  (cd "$PROJECT" && exec "$GOBBY_HOME/bin/ghook" --gobby-owned --cli=codex "--type=${step%%:*}") \
    < "$name.in" > "$name.tmp" 2>/dev/null
  /bin/mv "$name.tmp" "$name.out"
done
while [ ! -e done ]; do /bin/sleep 0.1; done
"#;

/// The window: draws the first prompt's answer and later the replaced code, then stays in the
/// pane's foreground. It breaks its own lines, as Codex does, and shorter than a code: gterm
/// joins the lines that the terminal wrapped.
const WINDOW: &str = r#"
for shown in first.out replaced; do
  while [ ! -e "$shown" ]; do [ -e done ] && exit; /bin/sleep 0.02; done
  /usr/bin/fold -w 30 "$shown"
done
: > drawn
while [ ! -e done ]; do /bin/sleep 0.1; done
"#;

/// Ends both stand-ins, on a failed assertion too.
struct Host<'a> {
    child: Child,
    dir: &'a Path,
}

impl Drop for Host<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.dir.join("done"), "");
        let _ = self.child.wait();
    }
}

impl Host<'_> {
    /// Hands the host the hook `name` and returns what ghook printed for it.
    fn hook(&self, name: &str, input: &Value) -> String {
        let ready = self.dir.join(format!("{name}.ready"));
        fs::write(&ready, input.to_string()).expect("write the hook's input");
        fs::rename(ready, self.dir.join(format!("{name}.in"))).expect("hand over the hook");
        let answer = self.dir.join(format!("{name}.out"));
        let deadline = Instant::now() + STEP;
        while !answer.exists() {
            assert!(Instant::now() < deadline, "ghook answers the {name} hook");
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::read_to_string(answer).expect("read the hook's answer")
    }
}

/// The code in the line `answer` brings.
fn code_in(answer: &str) -> Option<String> {
    let (_, rest) = answer.split_once(LINE)?;
    let code: String = rest
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    (code.len() == WRONG_CODE.len()).then_some(code)
}

fn peer_log_ends(logs: &Path) -> [u64; 2] {
    PEER_LOGS.map(|name| fs::metadata(logs.join(name)).map_or(0, |file| file.len()))
}

fn peer_proof_classes(logs: &Path, before: [u64; 2], after: [u64; 2]) -> BTreeSet<&'static str> {
    const CLASSES: [&str; 6] = [
        "incomplete_scan",
        "no_owner",
        "several_owners",
        "start_unread",
        "owner_changed",
        "claimant_unread",
    ];
    let mut classes = BTreeSet::new();
    for (index, name) in PEER_LOGS.into_iter().enumerate() {
        let Ok(mut file) = fs::File::open(logs.join(name)) else {
            continue;
        };
        let mut text = String::new();
        let count = after[index].saturating_sub(before[index]);
        if file.seek(SeekFrom::Start(before[index])).is_err()
            || file.take(count).read_to_string(&mut text).is_err()
        {
            continue;
        }
        classes.extend(
            text.lines()
                .filter(|line| {
                    line.contains("could not prove the socket peer")
                        || line.contains("could not read the socket peer's CLI")
                })
                .filter_map(|line| CLASSES.into_iter().find(|class| line.contains(class))),
        );
    }
    classes
}

fn input(daemon: &FullDaemon, thread: &str, hook_type: &str) -> Value {
    json!({
        "session_id": thread,
        "cwd": daemon.run_root().join("project"),
        "hook_event_name": hook_type,
        "source": "startup",
        "prompt": "go on",
    })
}

/// One prompt in a hand-typed window links its thread to the pane that shows the line, among
/// other live panes, and the next prompt brings no line. Neither a wrong code, a used one nor a
/// replaced one links another thread. Prints the pane count and the times.
#[test]
#[ignore = "live check: needs the ghook binary built beside gdaemon"]
fn a_prompt_links_its_window_among_real_panes() {
    let url = test_hub().expect("the live check requires the isolated test hub");
    let ghook = Path::new(GDAEMON).with_file_name("ghook");
    assert!(ghook.is_file(), "build ghook first");
    let daemon = start_daemon().expect("the full daemon starts");
    assert!(wait_for(|| admission_open(&daemon)), "admission opens");
    let home = daemon.run_root().join("home");
    fs::copy(&ghook, home.join("bin/ghook")).expect("install ghook in the test home");

    let codex = launch_dir().expect("a directory for the stand-ins");
    let dir = codex.path();
    link_signed_bash(&dir.join("codex")).expect("the stand-in codex");
    fs::write(dir.join("app-server"), HOST).expect("the host's script");
    fs::write(dir.join("resume"), WINDOW).expect("the window's script");
    let socket = format!("unix://{}/host.sock", dir.display());
    let host = Host {
        child: Command::new(dir.join("codex"))
            .args(["app-server", "--listen", &socket])
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("GOBBY_HOME", &home)
            .env("PROJECT", daemon.run_root().join("project"))
            .stdin(Stdio::null())
            .spawn()
            .expect("the shared host starts"),
        dir,
    };

    let mut config: tokio_postgres::Config = url.parse().expect("the isolated hub DSN parses");
    config.dbname(daemon.database_name().expect("a run database"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime");
    runtime.block_on(async {
        let (db, connection) = config
            .connect(tokio_postgres::NoTls)
            .await
            .expect("connect to the run database");
        tokio::spawn(connection);

        let address = daemon.front_door().replace("http://", "");
        let mut request = format!("ws://{address}/ws")
            .into_client_request()
            .expect("a websocket request");
        let bearer = format!("Bearer {}", daemon.operator_key());
        request.headers_mut().insert(
            "authorization",
            bearer.parse().expect("the operator key is a header value"),
        );
        let stream = TcpStream::connect(&address).await.expect("the front door");
        let (mut ws, _) = tokio_tungstenite::client_async(request, stream)
            .await
            .expect("the websocket upgrades");
        terminal_ws_frame(&mut ws, "connection_established", None).await;

        // Job control gives the typed command the pane's foreground, as an interactive shell does.
        let typed = format!(
            "cd '{}' && ./codex resume --remote '{socket}' {OTHER_THREAD}; exit",
            dir.display()
        );
        let mut window = String::new();
        for index in 0..=OTHER_PANES {
            let command = if index == OTHER_PANES {
                json!(["/bin/sh", "-mc", typed])
            } else if index == 0 {
                let wrong = format!("echo '{LINE}{WRONG_CODE}'; exec /bin/sh");
                json!(["/bin/sh", "-c", wrong])
            } else {
                json!(["/bin/sh"])
            };
            let id = format!("pane-{index}");
            let create = json!({
                "type": "terminal_create",
                "request_id": id,
                "project_id": PROJECT_ID,
                "rows": 24,
                "cols": 80,
                "command": command,
            });
            ws.send(Message::Text(create.to_string().into()))
                .await
                .expect("request a pane");
            let created = terminal_ws_frame(&mut ws, "terminal_create_result", Some(&id)).await;
            assert_eq!(created["success"], true, "pane {index}: {created}");
            window = created["terminal_id"].as_str().expect("a pane id").into();
        }

        let logs = home.join("logs");
        let before_start = peer_log_ends(&logs);
        host.hook("start", &input(&daemon, THREAD, "SessionStart"));
        let after_start = peer_log_ends(&logs);
        let answer = host.hook("first", &input(&daemon, THREAD, "UserPromptSubmit"));
        let answered = Instant::now();
        let code = code_in(&answer).unwrap_or_else(|| {
            let after_first = peer_log_ends(&logs);
            let start = peer_proof_classes(&logs, before_start, after_start);
            let first = peer_proof_classes(&logs, after_start, after_first);
            eprintln!("live pane socket proof (start): {start:?}");
            eprintln!("live pane socket proof (first prompt): {first:?}");
            panic!("the first prompt's answer brings a code");
        });

        let bound = "SELECT t.id::text FROM terminals t JOIN sessions s ON s.id = t.session_id \
                     WHERE s.external_id = $1";
        let linked = loop {
            let rows = db.query(bound, &[&THREAD]).await.expect("read the binding");
            if let Some(row) = rows.first() {
                assert_eq!(rows.len(), 1, "one pane holds the thread");
                break row.get::<_, String>(0);
            }
            assert!(answered.elapsed() < STEP, "the window is linked");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let linking = answered.elapsed();
        assert_eq!(linked, window, "the pane that shows the code");

        let (server, _) = url.rsplit_once('/').expect("the hub DSN names a database");
        let database = daemon.database_name().expect("a run database");
        let pool = Pool::build(
            &format!("{server}/{database}"),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-codex-window-live".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a pool on the run database");
        let machine = Uuid::parse_str(MACHINE_ID).expect("the machine id");
        let gterm = GtermRunHost::new(Arc::new(pool), home.clone(), machine);
        let started = Instant::now();
        let mut control = gterm.open().await.expect("the host's control connection");
        let listed = control.list().await.expect("the host lists its panes");
        let panes = listed.terminals;
        let mut shown = Vec::new();
        for pane in &panes {
            let id = pane["host_terminal_id"].as_str().expect("a host pane id");
            let screen = loop {
                match control.snapshot(id, "text", 262_144, 400).await {
                    Ok(screen) => break screen,
                    // The daemon reads the same pane at this moment.
                    Err(ControlError::Host { error, .. })
                        if error == "capture_busy" && started.elapsed() < STEP =>
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => panic!("the pane is readable: {error:?}"),
                }
            };
            let joined: String = screen.text.split_whitespace().collect();
            if joined.contains(&code) {
                shown.push(screen.text);
            }
        }
        let pass = started.elapsed();
        assert_eq!(panes.len(), OTHER_PANES + 1, "every pane is live");
        assert_eq!(shown.len(), 1, "one pane shows the code");
        assert!(!shown[0].contains(&code), "the code stands on two lines");

        let again = host.hook("second", &input(&daemon, THREAD, "UserPromptSubmit"));
        assert!(!again.contains(LINE), "a linked thread gets no second code");

        // Now the panes show a wrong code and the used one, then the lost thread's replaced one.
        host.hook("lost", &input(&daemon, LOST_THREAD, "SessionStart"));
        for (prompt, showing) in [
            ("wrong", "a wrong or used code"),
            ("old", "a replaced code"),
        ] {
            let answer = host.hook(prompt, &input(&daemon, LOST_THREAD, "UserPromptSubmit"));
            let open = code_in(&answer).expect("an unlinked thread gets a code");
            tokio::time::sleep(SEARCHED).await;
            let lost = db.query(bound, &[&LOST_THREAD]).await.expect("read it");
            assert!(lost.is_empty(), "{showing} links nothing");
            let held = db.query(bound, &[&THREAD]).await.expect("read it");
            assert_eq!(held.len(), 1, "{showing} takes no pane");
            assert_eq!(held[0].get::<_, String>(0), window);
            if prompt == "wrong" {
                fs::write(dir.join("ready"), format!("{LINE}{open}\n")).expect("write it");
                fs::rename(dir.join("ready"), dir.join("replaced")).expect("show it");
                assert!(wait_for(|| dir.join("drawn").exists()), "the code is drawn");
            }
        }
        println!(
            "live check: {} panes, one connection reads them all in {pass:?}, \
             linked {linking:?} after ghook's answer",
            panes.len()
        );
        ws.close(None).await.expect("close the websocket");
    });
    drop(host);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
