//! An operator key that names an agent's session over `/mcp` sets that session up first, so the
//! agent's block list holds for that same call. No other caller sets it up, and a refused call
//! stores nothing.
//!
//! The same cases run on the Python mount, whose other answers are printed for the comparison.

use gobby_core::api_key_format;
use gobby_daemon::front_door::admission::cookie::{SESSION_COOKIE, token_hash};

use super::*;

const WAIT: Duration = Duration::from_secs(30);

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
    /// Another agent, with its own credential.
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

struct Case {
    name: &'static str,
    sender: Sender,
    place: Place,
    row: Row,
}

/// The operator's key and a spawned agent of this machine.
const NAMED: Case = Case {
    name: "hub-key",
    sender: Sender::HubKey,
    place: Place::Here,
    row: SPAWNED,
};

/// A caller the setup is not for. Its call meets an unknown block list.
const NOT_SET_UP: Case = Case { row: HELD, ..NAMED };

const REFUSED: Row = Row {
    native: Want::Refused,
    ..HELD
};

/// A hand-started session of no named agent. Every admitted sender may call in it.
const ORDINARY: Row = Row {
    spawned: false,
    typed: false,
    native: Want::Runs,
    python: Want::Recorded,
    ..SPAWNED
};

const CASES: [Case; 15] = [
    NAMED,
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
        row: Row {
            obstacle: Obstacle::RunLocked,
            ..HELD
        },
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
        row: Row {
            python: Want::Runs,
            ..ORDINARY
        },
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
        ..NOT_SET_UP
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
        ..NOT_SET_UP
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
        ..NOT_SET_UP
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
        let transport = (case.sender != Sender::BreakGlass).then(|| open(&harness, &credential));
        let project = (case.place == Place::OtherProject).then(|| other_project(&harness));
        let send = |label: &str| {
            let started = Instant::now();
            let before = harness.recorded_calls().len();
            let (status, answer) = match &transport {
                Some(transport) => call(&harness, transport, &seat, project.as_deref()),
                None => {
                    let mut headers = with(credential.clone(), "x-gobby-call-id", label);
                    headers.push(("x-gobby-session-id", seat.session_id.clone()));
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
        let lock = obstruct(&harness, case.row.obstacle, &seat);
        judge(&harness, &seat, want, &label, &send(&label), &mut wrong);
        drop(lock);
        if case.row.obstacle == Obstacle::RunLocked {
            // The failed setup left nothing behind that stops the next call from completing it.
            let label = format!("{label}-released");
            let reply = send(&label);
            judge(&harness, &seat, Want::Enforced, &label, &reply, &mut wrong);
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

fn other_project(harness: &GatewayHarness) -> String {
    let project = uuid::Uuid::new_v4().to_string();
    harness.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
        &[&project, &format!("named-session-other-{project}")],
    );
    project
}

/// Opens an `/mcp` session under `credential`. Answers the headers of the calls in it.
fn open(
    harness: &GatewayHarness,
    credential: &[(&'static str, String)],
) -> Vec<(&'static str, String)> {
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "gw2-harness", "version": "1"},
        },
    });
    let (status, headers, body) = harness
        .mcp_exchange("POST", credential, Some(&initialize), WAIT)
        .expect("the initialize answers");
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
