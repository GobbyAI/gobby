//! An operator who names an agent's session over `/mcp`, with any of their keys or signed in with a
//! browser, sets that session up first, so the agent's block list holds for that same call. The
//! stored session alone says which machine and project apply. Another agent and the break-glass
//! key set nothing up, and a refused call stores nothing.
//!
//! The same cases run on the Python mount, whose other answers are printed for the comparison.

use std::thread::JoinHandle;

use gobby_core::api_key_format;
use gobby_daemon::front_door::admission::cookie::{SESSION_COOKIE, token_hash};

use super::*;

const WAIT: Duration = Duration::from_secs(30);
/// How long a change of the session waits for the setup to ask for the same row. Shorter than the
/// setup's share of a pass.
const SETUP_ASKS: Duration = Duration::from_secs(5);
/// Everything about a session and its run that decides who may act for it, and every credential.
/// A setup changes none of it.
const RIGHTS: &str = "SELECT jsonb_build_object(
        'session', (SELECT jsonb_build_array(machine_id, project_id, source, status,
                                             agent_run_id, agent_depth)
                    FROM sessions WHERE id = $1::text::uuid),
        'runs', (SELECT jsonb_agg(jsonb_build_array(id, machine_id, parent_session_id,
                                                    child_session_id, agent_name, status)
                                  ORDER BY id)
                 FROM agent_runs WHERE child_session_id = $1::text::uuid),
        'keys', (SELECT jsonb_agg(jsonb_build_array(id, user_id, machine_id) ORDER BY id)
                 FROM api_keys),
        'logins', (SELECT jsonb_agg(jsonb_build_array(id, user_id) ORDER BY id)
                   FROM auth_sessions)
    )::text";

/// Who names the session.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sender {
    /// The operator's key, issued for the hub.
    HubKey,
    /// A key of the same user, issued for another machine.
    KeyOfOtherMachine,
    /// A key of another user, issued for the hub.
    KeyOfOtherUser,
    /// The operator, signed in with a browser.
    Browser,
    /// The same login over REST, where the wrapper names the session in a header.
    BrowserOverRest,
    /// That login over REST, which also names the session's run.
    BrowserOverRestWithRun,
    /// Another agent, with its own credential, which `/mcp` refuses. It calls over REST.
    OtherAgent,
    /// The break-glass key, which opens no `/mcp` session of its own here and calls over REST.
    BreakGlass,
}

/// What differs from a session of this machine, called in its own project.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Here,
    /// The call names another project.
    OtherProject,
    /// The session and its run belong to another machine of the same user.
    OtherMachine,
}

/// What happens to the session after the call read it and before the setup holds its row.
#[derive(Clone, Copy, PartialEq)]
enum Meanwhile {
    Nothing,
    /// It moves to another machine.
    Moves,
    /// It ends.
    Ends,
}

/// What the session went through before the call.
#[derive(Clone, Copy, PartialEq)]
enum Past {
    /// Nothing. It stores no limits.
    New,
    /// An earlier call set it up. Its definition blocks nothing, so the stored limits allow the
    /// tool and only a failed setup can refuse it.
    SetUp,
    /// The same, and it has ended since.
    SetUpAndEnded,
}

struct Case {
    name: &'static str,
    sender: Sender,
    place: Place,
    past: Past,
    meanwhile: Meanwhile,
    row: Row,
}

/// The operator's key and a spawned agent of this machine.
const NAMED: Case = Case {
    name: "hub-key",
    sender: Sender::HubKey,
    place: Place::Here,
    past: Past::New,
    meanwhile: Meanwhile::Nothing,
    row: SPAWNED,
};

/// The setup of a session that stores its limits fails. Python goes on with the stored ones.
const SET_UP_BEFORE: Case = Case {
    past: Past::SetUp,
    row: Row {
        obstacle: Obstacle::SessionLocked,
        ..HELD
    },
    ..NAMED
};

/// The setup fails, so the call is refused and can be sent again.
const SETUP_FAILS: Case = Case {
    row: Row {
        obstacle: Obstacle::RunLocked,
        ..HELD
    },
    ..NAMED
};

const REFUSED: Row = Row {
    native: Want::Refused,
    ..HELD
};

/// A hand-started session of no named agent. Every admitted sender may call in it.
const ORDINARY: Row = Row {
    spawned: false,
    typed: false,
    native: Want::Runs,
    python: Want::Runs,
    ..SPAWNED
};

const CASES: [Case; 29] = [
    NAMED,
    Case {
        name: "hub-key-set-up-before-overrun",
        ..SET_UP_BEFORE
    },
    Case {
        name: "browser-set-up-before-overrun",
        sender: Sender::Browser,
        ..SET_UP_BEFORE
    },
    Case {
        name: "hub-key-set-up-before-session-ends",
        meanwhile: Meanwhile::Ends,
        row: HELD,
        ..SET_UP_BEFORE
    },
    // No setup applies to a session that had ended before the call, and its stored limits hold.
    Case {
        name: "hub-key-set-up-before-and-ended",
        past: Past::SetUpAndEnded,
        row: Row {
            native: Want::Runs,
            python: Want::Runs,
            ..SPAWNED
        },
        ..NAMED
    },
    // A session of no agent has no limits to wait for, so a failed setup does not stop it.
    Case {
        name: "hub-key-ordinary-session-overrun",
        row: Row {
            obstacle: Obstacle::SessionLocked,
            ..ORDINARY
        },
        ..NAMED
    },
    Case {
        name: "browser-over-rest",
        sender: Sender::BrowserOverRest,
        row: Row {
            native: Want::MissingRun,
            python: Want::MissingRun,
            ..SPAWNED
        },
        ..NAMED
    },
    Case {
        name: "browser-over-rest-run-locked",
        sender: Sender::BrowserOverRest,
        row: Row {
            native: Want::MissingRun,
            python: Want::MissingRun,
            obstacle: Obstacle::RunLocked,
            ..SPAWNED
        },
        ..NAMED
    },
    Case {
        name: "browser-over-rest-with-run",
        sender: Sender::BrowserOverRestWithRun,
        ..NAMED
    },
    Case {
        name: "browser-over-rest-with-run-run-locked",
        sender: Sender::BrowserOverRestWithRun,
        ..SETUP_FAILS
    },
    Case {
        name: "hub-key-overrun",
        row: Row {
            obstacle: Obstacle::SessionLocked,
            ..HELD
        },
        ..NAMED
    },
    Case {
        name: "hub-key-run-locked",
        ..SETUP_FAILS
    },
    Case {
        name: "hub-key-session-moves",
        meanwhile: Meanwhile::Moves,
        row: HELD,
        ..NAMED
    },
    Case {
        name: "hub-key-session-ends",
        meanwhile: Meanwhile::Ends,
        row: HELD,
        ..NAMED
    },
    Case {
        name: "hub-key-other-project",
        place: Place::OtherProject,
        ..NAMED
    },
    Case {
        name: "hub-key-session-of-other-machine",
        place: Place::OtherMachine,
        ..NAMED
    },
    Case {
        name: "hub-key-ordinary-session",
        row: ORDINARY,
        ..NAMED
    },
    Case {
        name: "hub-key-other-project-ordinary-session",
        place: Place::OtherProject,
        row: ORDINARY,
        ..NAMED
    },
    Case {
        name: "key-of-other-machine",
        sender: Sender::KeyOfOtherMachine,
        ..NAMED
    },
    Case {
        name: "key-of-other-machine-run-locked",
        sender: Sender::KeyOfOtherMachine,
        ..SETUP_FAILS
    },
    Case {
        name: "key-of-other-machine-ordinary-session",
        sender: Sender::KeyOfOtherMachine,
        row: ORDINARY,
        ..NAMED
    },
    Case {
        name: "key-of-other-user",
        sender: Sender::KeyOfOtherUser,
        ..NAMED
    },
    Case {
        name: "key-of-other-user-run-locked",
        sender: Sender::KeyOfOtherUser,
        ..SETUP_FAILS
    },
    Case {
        name: "key-of-other-user-ordinary-session",
        sender: Sender::KeyOfOtherUser,
        row: ORDINARY,
        ..NAMED
    },
    Case {
        name: "browser",
        sender: Sender::Browser,
        ..NAMED
    },
    Case {
        name: "browser-run-locked",
        sender: Sender::Browser,
        ..SETUP_FAILS
    },
    Case {
        name: "browser-ordinary-session",
        sender: Sender::Browser,
        row: ORDINARY,
        ..NAMED
    },
    Case {
        name: "other-agent",
        sender: Sender::OtherAgent,
        row: REFUSED,
        ..NAMED
    },
    Case {
        name: "break-glass",
        sender: Sender::BreakGlass,
        row: REFUSED,
        ..NAMED
    },
];

#[test]
fn the_native_daemon_sets_up_an_agents_session_an_operator_key_names() {
    named_sessions(true);
}

#[test]
fn the_python_daemon_sets_up_an_agents_session_an_operator_key_names() {
    named_sessions(false);
}

fn named_sessions(native: bool) {
    let harness = start(native);
    wait_for_worker(&harness);
    let mut wrong = Vec::new();
    let mut sessions = Vec::new();
    for case in &CASES {
        let label = format!("operator-{}", case.name);
        let seat = seat(&harness, &case.row, &label);
        if case.place == Place::OtherMachine {
            move_to_other_machine(&harness, &seat);
        }
        let credential = credential(&harness, case.sender);
        // The `/mcp` session opens before the obstacle, so only the call meets it.
        let transport = match case.sender {
            Sender::OtherAgent => {
                let (status, _, body) = initialize(&harness, &credential);
                if status != 401 {
                    wrong.push(format!("{label}: /mcp answered an agent {status}: {body}"));
                }
                None
            }
            Sender::BreakGlass | Sender::BrowserOverRest | Sender::BrowserOverRestWithRun => None,
            _ => Some(open(&harness, &credential)),
        };
        let project = (case.place == Place::OtherProject).then(|| other_project(&harness));
        let send = |label: &str| {
            let started = Instant::now();
            let before = harness.recorded_calls().len();
            let (status, answer) = match &transport {
                Some(transport) => call(&harness, transport, &seat, project.as_deref()),
                None => {
                    let headers = with(credential.clone(), "x-gobby-call-id", label);
                    let mut headers = with(headers, "x-gobby-session-id", &seat.session_id);
                    if case.sender == Sender::BrowserOverRestWithRun {
                        let run = seat
                            .run_id
                            .as_deref()
                            .expect("the agent's session has a run");
                        headers = with(headers, "x-gobby-agent-run-id", run);
                    }
                    post(&harness, CALL_PATH, &headers, &tool_call())
                }
            };
            let text = answer.to_string();
            Reply {
                ran: harness.recorded_calls().len() != before,
                unavailable: text.contains("policy evaluation unavailable"),
                status,
                answer,
                text,
                elapsed: started.elapsed(),
            }
        };
        let want = if native {
            case.row.native
        } else {
            case.row.python
        };
        if case.past != Past::New {
            allow_the_tool(&harness, &seat);
            let label = format!("{label}-first");
            let reply = send(&label);
            judge(&harness, &seat, Want::Runs, &label, &reply, &mut wrong);
        }
        if case.past == Past::SetUpAndEnded {
            let ended = harness.execute(
                "UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid",
                &[&seat.session_id],
            );
            assert_eq!(ended, 1, "the session ends");
        }
        let limits = limits(&harness, &seat);
        let before = rights(&harness, &seat);
        let lock = obstruct(&harness, case.row.obstacle, &seat);
        let change = change_meanwhile(&harness, case, &seat);
        let reply = send(&label);
        if case.past != Past::New && want == Want::Held {
            judge_set_up_before(&harness, &seat, &limits, &label, &reply, &mut wrong);
        } else {
            judge(&harness, &seat, want, &label, &reply, &mut wrong);
        }
        drop(lock);
        match change {
            Some(change) => {
                let asked = change.join().expect("the session changes");
                println!("block list: {label} recheck_waited_for_the_row={asked}");
                if native && !asked {
                    wrong.push(format!("{label}: no recheck waited for the changing row"));
                }
            }
            // The setup gives nobody a right: not the sender, and not the session it sets up.
            None if native && rights(&harness, &seat) != before => {
                wrong.push(format!("{label}: the call changed who may act"));
            }
            None => {}
        }
        if case.sender == Sender::BrowserOverRest {
            // The list of every tool asks for no run, unlike the call.
            let headers = with(credential.clone(), "x-gobby-session-id", &seat.session_id);
            let (status, _, body) = harness
                .exchange("GET", "/api/mcp/tools", &headers, None, WAIT)
                .expect("the tool list answers");
            println!("block list: {label} tool_list_status={status}");
            if status != 200 {
                wrong.push(format!("{label}: the tool list answered {status}: {body}"));
            }
        }
        if case.row.obstacle == Obstacle::RunLocked {
            // The failed setup left nothing behind that stops the next call from completing it.
            let label = format!("{label}-released");
            let reply = send(&label);
            let want = match want {
                Want::MissingRun => Want::MissingRun,
                _ => Want::Enforced,
            };
            judge(&harness, &seat, want, &label, &reply, &mut wrong);
        } else if case.past == Past::SetUp && case.row.obstacle == Obstacle::SessionLocked {
            let label = format!("{label}-released");
            let reply = send(&label);
            judge(&harness, &seat, Want::Runs, &label, &reply, &mut wrong);
        }
        sessions.push(seat.session_id);
    }
    print_daemon_log(&harness.gobby_home(), &sessions);
    harness.teardown();
    assert!(
        wrong.is_empty(),
        "native={native}, {} wrong answers:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Takes the tool off the block list of `seat`'s definition.
fn allow_the_tool(harness: &GatewayHarness, seat: &Seat) {
    let changed = harness.execute(
        "UPDATE agent_definitions
         SET definition_json = jsonb_set(definition_json, '{blocked_mcp_tools}', '[]'::jsonb)
         WHERE name = $1",
        &[&seat.definition],
    );
    assert_eq!(changed, 1, "the definition blocks nothing");
}

/// The agent, its limits and the setup's marker, as `seat`'s session stores them.
fn limits(harness: &GatewayHarness, seat: &Seat) -> [Option<Value>; 4] {
    ["_agent_type", BLOCK_LIST, BLOCKED_TOOLS, COMPLETED]
        .map(|name| harness.stored_variable(&seat.session_id, name))
}

/// A session that stored `before` meets a failed setup: the call is refused as unavailable, the
/// tool does not run, and the stored limits stay.
fn judge_set_up_before(
    harness: &GatewayHarness,
    seat: &Seat,
    before: &[Option<Value>; 4],
    label: &str,
    reply: &Reply,
    wrong: &mut Vec<String>,
) {
    let after = limits(harness, seat);
    println!(
        "block list: {label} session={} set_up_before ran={} status={} elapsed_ms={} \
         before={before:?} after={after:?} {}",
        seat.session_id,
        reply.ran,
        reply.status,
        reply.elapsed.as_millis(),
        reply.answer
    );
    if before.iter().any(Option::is_none) {
        wrong.push(format!("{label}: the first call set up nothing"));
    }
    if reply.ran || !reply.unavailable || after != *before {
        wrong.push(format!(
            "{label}: want a refusal as unavailable and unchanged limits, ran={} status={} {}",
            reply.ran, reply.status, reply.text
        ));
    }
}

/// The headers `sender` proves itself with. Never printed.
fn credential(harness: &GatewayHarness, sender: Sender) -> Vec<(&'static str, String)> {
    match sender {
        Sender::HubKey => vec![(
            "authorization",
            format!("Bearer {}", harness.operator_key()),
        )],
        Sender::KeyOfOtherMachine => {
            let user = operator_user(harness);
            let machine = machine_of(harness, &user);
            vec![("authorization", plant_key(harness, &user, &machine))]
        }
        Sender::KeyOfOtherUser => {
            let user = uuid::Uuid::new_v4().to_string();
            harness.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1::text::uuid, $2, 'Other User', 'unused')",
                &[&user, &format!("{user}@example.test")],
            );
            vec![("authorization", plant_key(harness, &user, SEED_MACHINE_ID))]
        }
        Sender::BrowserOverRest | Sender::BrowserOverRestWithRun => with(
            credential(harness, Sender::Browser),
            "x-gobby-mcp-wrapper-protocol-version",
            "1",
        ),
        Sender::Browser => {
            let cookie = uuid::Uuid::new_v4().to_string();
            harness.execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
                &[&operator_user(harness), &token_hash(&cookie)],
            );
            vec![("cookie", format!("{SESSION_COOKIE}={cookie}"))]
        }
        Sender::OtherAgent => harness.agent_session(SEED_PROJECT_ID).headers(),
        Sender::BreakGlass => vec![
            ("x-gobby-break-glass", harness.break_glass()),
            ("x-gobby-mcp-wrapper-protocol-version", "1".to_owned()),
        ],
    }
}

/// The installed user, who owns the operator's key.
fn operator_user(harness: &GatewayHarness) -> String {
    let rows = harness.query(
        "SELECT user_id::text FROM api_keys ORDER BY created_at LIMIT 1",
        &[],
    );
    rows.first().expect("the seed installed a key").get(0)
}

/// A live key of `user` for `machine`, as its bearer.
fn plant_key(harness: &GatewayHarness, user: &str, machine: &str) -> String {
    let key = api_key_format::generate();
    harness.execute(
        "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'fixture')",
        &[
            &user,
            &machine,
            &api_key_format::hash(&key),
            &api_key_format::hint(&key),
        ],
    );
    format!("Bearer {key}")
}

/// A new machine `user` owns.
fn machine_of(harness: &GatewayHarness, user: &str) -> String {
    let machine = uuid::Uuid::new_v4().to_string();
    harness.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
        &[&machine, &user],
    );
    machine
}

fn move_to_other_machine(harness: &GatewayHarness, seat: &Seat) {
    let machine = machine_of(harness, &operator_user(harness));
    let run_id = seat.run_id.as_deref().expect("a spawned seat has its run");
    for (statement, id) in [
        (
            "UPDATE sessions SET machine_id = $1::text::uuid WHERE id = $2::text::uuid",
            seat.session_id.as_str(),
        ),
        (
            "UPDATE agent_runs SET machine_id = $1::text::uuid WHERE id = $2::text::uuid",
            run_id,
        ),
    ] {
        assert_eq!(harness.execute(statement, &[&machine, &id]), 1);
    }
}

/// What [`RIGHTS`] reads for `seat`'s session.
fn rights(harness: &GatewayHarness, seat: &Seat) -> String {
    let rows = harness.query(RIGHTS, &[&seat.session_id]);
    rows.first().expect("one row of rights").get(0)
}

/// Changes `seat`'s session in a transaction that holds its row, and commits once the setup's
/// recheck waits for that row. So the call read the session as it was, and the recheck meets it
/// changed. Answers whether the recheck was seen waiting: the activation's own row lock for a new
/// session, the step recovery's for one set up before, which activates nothing.
fn change_meanwhile(
    harness: &GatewayHarness,
    case: &Case,
    seat: &Seat,
) -> Option<JoinHandle<bool>> {
    let recheck = match case.past {
        Past::New => "%FROM sessions%FOR NO KEY UPDATE",
        Past::SetUp | Past::SetUpAndEnded => "%FROM sessions%FOR SHARE",
    };
    let (statement, value) = match case.meanwhile {
        Meanwhile::Nothing => return None,
        Meanwhile::Moves => (
            "UPDATE sessions SET machine_id = $1::text::uuid WHERE id = $2::text::uuid",
            machine_of(harness, &operator_user(harness)),
        ),
        Meanwhile::Ends => (
            "UPDATE sessions SET status = $1 WHERE id = $2::text::uuid",
            "expired".to_owned(),
        ),
    };
    // With these columns filled the setup has nothing to take from the run, whose write would
    // otherwise meet the held row first.
    let filled = harness.execute(
        "UPDATE sessions SET workflow_name = 'fixture', original_prompt = 'Synthetic prompt.'
         WHERE id = $1::text::uuid",
        &[&seat.session_id],
    );
    assert_eq!(filled, 1, "the session has its own columns");
    let mut holder = harness.connect();
    let mut watcher = harness.connect();
    let pid: i32 = holder
        .query_one("SELECT pg_backend_pid()", &[])
        .expect("read the holder's process id")
        .get(0);
    holder.batch_execute("BEGIN").expect("open the change");
    let changed = holder
        .execute(statement, &[&value, &seat.session_id])
        .expect("change the session");
    assert_eq!(changed, 1, "the change meets its session");
    Some(std::thread::spawn(move || {
        let until = Instant::now() + SETUP_ASKS;
        let mut asked = false;
        while !asked && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            asked = watcher
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE $1 = ANY(pg_blocking_pids(pid))
                       AND query LIKE $2)",
                    &[&pid, &recheck],
                )
                .expect("look for the setup")
                .get(0);
        }
        holder.batch_execute("COMMIT").expect("commit the change");
        asked
    }))
}

fn other_project(harness: &GatewayHarness) -> String {
    let project = uuid::Uuid::new_v4().to_string();
    harness.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
        &[&project, &format!("named-session-other-{project}")],
    );
    project
}

/// Asks `/mcp` for a session under `credential`.
fn initialize(
    harness: &GatewayHarness,
    credential: &[(&'static str, String)],
) -> (u16, Vec<(String, String)>, String) {
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "gw2-harness", "version": "1"},
        },
    });
    harness
        .mcp_exchange("POST", credential, Some(&initialize), WAIT)
        .expect("the initialize answers")
}

/// Opens an `/mcp` session under `credential`. Answers the headers of the calls in it.
fn open(
    harness: &GatewayHarness,
    credential: &[(&'static str, String)],
) -> Vec<(&'static str, String)> {
    let (status, headers, body) = initialize(harness, credential);
    assert_eq!(status, 200, "initialize answered {body}");
    let transport = headers
        .into_iter()
        .find_map(|(name, value)| (name == "mcp-session-id").then_some(value))
        .expect("initialize names a session");
    let mut headers = credential.to_vec();
    headers.push(("mcp-session-id", transport));
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (status, _, body) = harness
        .mcp_exchange("POST", &headers, Some(&initialized), WAIT)
        .expect("the initialized notification answers");
    assert!(
        status < 300,
        "the initialized notification answered {status}: {body}"
    );
    headers
}

/// Calls the blocked tool through the wrapper, which names `seat`'s session.
fn call(
    harness: &GatewayHarness,
    headers: &[(&'static str, String)],
    seat: &Seat,
    project: Option<&str>,
) -> (u16, Value) {
    let mut arguments = tool_call();
    arguments["session_id"] = json!(seat.session_id);
    if let Some(project) = project {
        arguments["project_id"] = json!(project);
    }
    let body = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": arguments},
    });
    let (status, _, body) = harness
        .mcp_exchange("POST", headers, Some(&body), WAIT)
        .expect("the call answers");
    let answer = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .and_then(|data| serde_json::from_str(data.trim()).ok())
        .unwrap_or(Value::String(body));
    (status, answer)
}
