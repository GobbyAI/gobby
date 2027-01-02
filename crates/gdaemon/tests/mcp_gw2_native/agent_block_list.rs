//! An agent definition's block list holds for the session's first event: a gateway call, and the
//! provider hook that announces the same call.
//!
//! Each row gets a fresh session and names what the native daemon must answer. The same rows run
//! on the Python mount, where only the rows Python is known to refuse or allow are checked; its
//! other answers are printed for the comparison.

use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, NATIVE_EXTERNAL_FIXTURE, RECORDING_SERVER, RECORDING_TOOL,
    SEED_MACHINE_ID, SEED_PROJECT_ID, route_hooks_to_python, seed_recording_server,
};
use crate::mcp_gw2_agent::{CALL_PATH, poll_fixture, post, with};
use crate::mcp_gw2_replay::print_daemon_log;

mod operator_key;

/// How long the worker may take to be admitted after the front door is ready.
const ADMITTED: Duration = Duration::from_secs(240);
const BLOCK_LIST: &str = "_agent_blocked_mcp_tools";
const BLOCKED_TOOLS: &str = "_agent_blocked_tools";
/// The marker of a completed activation repair.
const COMPLETED: &str = "_session_activation_completed";
/// Longer than the reconcile's share of a pass, shorter than the pass.
const SESSION_LOCK: &str = "SET idle_in_transaction_session_timeout = '12s'; BEGIN";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Door {
    Gateway,
    Hook,
}

/// What a row's tool call must meet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Want {
    /// The definition's block list refuses it, and the list is stored.
    Enforced,
    /// Refused as unavailable: nothing ran, and no block list or completion marker was stored.
    Held,
    /// Refused, whatever the text, with nothing stored. The definition itself may answer first.
    Refused,
    /// The front door refuses the credential, before any rule, with nothing stored.
    NotAdmitted,
    /// The agent's session is named without its run: this exact 403, with nothing stored.
    MissingRun,
    /// The call is allowed.
    Runs,
    /// Printed only.
    Recorded,
}

#[derive(Clone, Copy, PartialEq)]
enum Definition {
    Valid,
    Disabled,
    Invalid,
    TerminalBackend,
    Missing,
    /// Valid, and its block list names another tool than the one the rows call.
    OtherTool,
}

impl Definition {
    /// The one entry of a readable definition's `blocked_mcp_tools`.
    fn blocked(self) -> String {
        let tool = if self == Self::OtherTool {
            "another_tool"
        } else {
            RECORDING_TOOL
        };
        format!("{RECORDING_SERVER}:{tool}")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Obstacle {
    None,
    NoRun,
    OtherMachine,
    OtherChild,
    RunLocked,
    SessionLocked,
}

/// Who sends a row's hook. Every form but the first is the run itself, with the credential and
/// the headers ghook sends for it, and runs through the hook alone.
#[derive(Clone, Copy, PartialEq)]
enum Caller {
    /// No run and no session header. The provider's id finds the session.
    Unspawned,
    /// The run names its own session.
    Run,
    /// The run names no session.
    RunWithoutSession,
    /// The run names a session of another seat.
    RunOfOtherSession,
    /// The run names its own session as `#N`, which admission takes and the door binds to no row.
    RunByNumber,
}

/// The `#N` the one [`Caller::RunByNumber`] session is named by.
const SESSION_NUMBER: i32 = 900_001;
/// The numbers of the [`Row::numbered`] sessions, each used once.
static NEXT_NUMBER: AtomicI32 = AtomicI32::new(SESSION_NUMBER + 1);

#[derive(Clone, Copy)]
struct Row {
    name: &'static str,
    caller: Caller,
    spawned: bool,
    /// The run stores the agent's name.
    run_named: bool,
    /// The session stores `_agent_type`.
    typed: bool,
    /// The session has a number, so its activation asks for a workspace folder. The harness
    /// project's name has spaces, which no folder name may have, so the folder is refused.
    numbered: bool,
    definition: Definition,
    obstacle: Obstacle,
    native: Want,
    python: Want,
}

/// A spawned agent of a valid definition, named on its run and its session.
const SPAWNED: Row = Row {
    name: "named-run",
    caller: Caller::Unspawned,
    spawned: true,
    run_named: true,
    typed: true,
    numbered: false,
    definition: Definition::Valid,
    obstacle: Obstacle::None,
    native: Want::Enforced,
    python: Want::Enforced,
};

/// A spawned agent whose activation is held. Python's answer is printed.
const HELD: Row = Row {
    native: Want::Held,
    python: Want::Recorded,
    ..SPAWNED
};

const ROWS: [Row; 24] = [
    SPAWNED,
    Row {
        name: "named-run-own-session",
        caller: Caller::Run,
        ..SPAWNED
    },
    Row {
        name: "named-run-no-session",
        caller: Caller::RunWithoutSession,
        native: Want::NotAdmitted,
        ..HELD
    },
    Row {
        name: "named-run-other-session",
        caller: Caller::RunOfOtherSession,
        native: Want::NotAdmitted,
        ..HELD
    },
    Row {
        name: "named-run-session-number",
        caller: Caller::RunByNumber,
        ..HELD
    },
    Row {
        name: "nameless-run",
        run_named: false,
        ..SPAWNED
    },
    Row {
        name: "nameless-run-untyped-session",
        run_named: false,
        typed: false,
        ..HELD
    },
    Row {
        name: "no-run",
        obstacle: Obstacle::NoRun,
        ..HELD
    },
    Row {
        name: "run-of-another-machine",
        obstacle: Obstacle::OtherMachine,
        ..HELD
    },
    Row {
        name: "run-of-another-child",
        obstacle: Obstacle::OtherChild,
        ..HELD
    },
    Row {
        name: "definition-disabled",
        definition: Definition::Disabled,
        native: Want::Refused,
        ..HELD
    },
    Row {
        name: "definition-missing",
        definition: Definition::Missing,
        native: Want::Refused,
        ..HELD
    },
    Row {
        name: "definition-invalid",
        definition: Definition::Invalid,
        ..HELD
    },
    Row {
        name: "definition-terminal-backend",
        definition: Definition::TerminalBackend,
        ..HELD
    },
    Row {
        name: "run-locked",
        obstacle: Obstacle::RunLocked,
        ..HELD
    },
    Row {
        name: "reconcile-overrun",
        obstacle: Obstacle::SessionLocked,
        ..HELD
    },
    // A refused workspace folder alone refuses no call: the definition's own lists decide it.
    Row {
        name: "folder-refused",
        numbered: true,
        ..SPAWNED
    },
    Row {
        name: "folder-refused-allowed-tool",
        numbered: true,
        definition: Definition::OtherTool,
        native: Want::Runs,
        python: Want::Runs,
        ..SPAWNED
    },
    // Lists that cannot be read still refuse it.
    Row {
        name: "folder-refused-definition-invalid",
        numbered: true,
        definition: Definition::Invalid,
        ..HELD
    },
    // A hand-started session bound to a named agent. A lasting failure follows Python.
    Row {
        name: "hand-started-overrun",
        spawned: false,
        obstacle: Obstacle::SessionLocked,
        ..HELD
    },
    Row {
        name: "hand-started-definition-disabled",
        spawned: false,
        definition: Definition::Disabled,
        native: Want::Recorded,
        ..HELD
    },
    Row {
        name: "hand-started-definition-missing",
        spawned: false,
        definition: Definition::Missing,
        native: Want::Recorded,
        ..HELD
    },
    Row {
        name: "hand-started-definition-terminal-backend",
        spawned: false,
        definition: Definition::TerminalBackend,
        native: Want::Recorded,
        ..HELD
    },
    // The control: no spawn and no named agent, with the activation held.
    Row {
        name: "ordinary-session-overrun",
        spawned: false,
        typed: false,
        obstacle: Obstacle::SessionLocked,
        native: Want::Runs,
        python: Want::Runs,
        ..SPAWNED
    },
];

struct Seat {
    session_id: String,
    run_id: Option<String>,
    headers: Vec<(&'static str, String)>,
    definition: String,
    /// The credential and identity the seat's hooks send. Never printed.
    hook_headers: Vec<(&'static str, String)>,
    /// The stored definition cannot be read, which the gateway reports in its own words.
    invalid_definition: bool,
    /// The run does not match the session, so the credential itself may be refused first.
    mismatched_run: bool,
}

#[test]
fn the_native_daemon_holds_an_agents_block_list_from_its_first_event() {
    first_events(true);
}

#[test]
fn the_python_daemon_holds_an_agents_block_list_from_its_first_event() {
    first_events(false);
}

/// A daemon whose gateway and hooks answer natively, or the Python ones behind the same door.
fn start(native: bool) -> GatewayHarness {
    let selection: &[&str] = if native {
        &[NATIVE_EXTERNAL_FIXTURE]
    } else {
        &[]
    };
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(move |context| {
                if !native {
                    route_hooks_to_python(context)?;
                }
                seed_recording_server(context)
            })),
            native_mount: native,
            ..HarnessOptions::default()
        },
        selection,
    )
}

fn wait_for_worker(harness: &GatewayHarness) {
    poll_fixture(Instant::now() + ADMITTED, || {
        let (_, health) = harness.get("/api/health");
        (health["gdaemon"]["admission"]["state"] == "open").then_some(())
    })
    .expect("the worker is admitted");
}

fn first_events(native: bool) {
    let harness = start(native);
    let mut wrong = Vec::new();
    // The front door answers before the worker is admitted. Such a call may be refused for any
    // reason, and it never runs the tool.
    let early = seat(&harness, &SPAWNED, "early");
    let (handled, _) = gateway_call(&harness, &early, "early");
    if handled != 0 {
        wrong.push("before admission: the tool ran".to_owned());
    }
    wait_for_worker(&harness);

    let mut sessions = vec![early.session_id];
    for row in &ROWS {
        for door in [Door::Gateway, Door::Hook] {
            let sender = match (door, row.caller) {
                (Door::Gateway, Caller::Unspawned) => "",
                (Door::Gateway, _) => continue,
                (Door::Hook, Caller::Unspawned) => "-of-unspawned-caller",
                (Door::Hook, _) => "-of-run",
            };
            let label = format!("{}-{door:?}{sender}", row.name).to_lowercase();
            let seat = seat(&harness, row, &label);
            let lock = obstruct(&harness, row.obstacle, &seat);
            let want = match (native, door, row.native) {
                (false, ..) => row.python,
                // The hook finds the session's own run and links it again, as Python does.
                (true, Door::Hook, Want::Held) if row.obstacle == Obstacle::NoRun => Want::Enforced,
                // The hook waits for the locked session first, so its reconcile starts unlocked.
                (true, Door::Hook, Want::Held) if row.obstacle == Obstacle::SessionLocked => {
                    Want::Enforced
                }
                _ => row.native,
            };
            check(&harness, &seat, door, want, &label, &mut wrong);
            if row.numbered {
                check_refused_folder(&harness, &seat, row.definition, want, &label, &mut wrong);
            }
            if row.obstacle == Obstacle::RunLocked {
                // A prompt stays open while the block list is unknown.
                let (status, reply) = hook(&harness, &seat, "UserPromptSubmit", &label);
                println!("block list: {label} prompt status={status} {reply}");
                if status != 200 || reply["decision"] == "block" {
                    wrong.push(format!("{label}: the prompt was refused"));
                }
            }
            drop(lock);
            if row.obstacle == Obstacle::RunLocked {
                let label = format!("{label}-released");
                check(&harness, &seat, door, Want::Enforced, &label, &mut wrong);
            }
            sessions.push(seat.session_id);
        }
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

/// A session of `row`, before its first event, with its own definition.
fn seat(harness: &GatewayHarness, row: &Row, label: &str) -> Seat {
    let definition = format!("synthetic-{label}");
    if row.definition != Definition::Missing {
        let mut body = json!({
            "name": definition,
            "prompts": {"agent": "Synthetic blocked seat."},
            "workflows": {"rule_selectors": {}},
            "blocked_mcp_tools": [row.definition.blocked()],
        });
        match row.definition {
            Definition::Invalid => body["blocked_mcp_tools"] = json!(5),
            Definition::TerminalBackend => body["terminal_backend"] = json!("synthetic"),
            _ => {}
        }
        let enabled = row.definition != Definition::Disabled;
        assert_eq!(
            harness.execute(
                "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json)
                 VALUES (gen_random_uuid(), $1, $2, 'installed', '[]'::jsonb, $3)",
                &[&definition, &enabled, &body],
            ),
            1
        );
    }
    let mismatched_run = matches!(
        row.obstacle,
        Obstacle::NoRun | Obstacle::OtherMachine | Obstacle::OtherChild
    );
    let invalid_definition = row.definition == Definition::Invalid;
    let seat = if row.spawned {
        let agent = harness.nameless_agent_session(SEED_PROJECT_ID);
        Seat {
            headers: agent.headers(),
            hook_headers: hook_headers(harness, row.caller, agent.headers(), &agent.session_id),
            session_id: agent.session_id,
            run_id: Some(agent.run_id),
            definition,
            invalid_definition,
            mismatched_run,
        }
    } else {
        let credential = harness.session_credential(SEED_PROJECT_ID);
        Seat {
            headers: vec![
                ("authorization", format!("Bearer {}", credential.token)),
                ("x-gobby-caller-project-id", credential.project_id),
                ("x-gobby-session-id", credential.session_id.clone()),
            ],
            hook_headers: vec![("x-gobby-break-glass", harness.break_glass())],
            session_id: credential.session_id,
            run_id: None,
            definition,
            invalid_definition,
            mismatched_run,
        }
    };
    if row.run_named
        && let Some(run_id) = &seat.run_id
    {
        harness.execute(
            "UPDATE agent_runs SET agent_name = $1 WHERE id = $2::text::uuid",
            &[&seat.definition, run_id],
        );
    }
    if row.typed {
        harness.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2)
             ON CONFLICT (session_id) DO UPDATE
             SET variables = session_variables.variables || EXCLUDED.variables",
            &[&seat.session_id, &json!({"_agent_type": seat.definition})],
        );
    }
    if row.numbered {
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        let numbered = harness.execute(
            "UPDATE sessions SET seq_num = $2 WHERE id = $1::text::uuid",
            &[&seat.session_id, &number],
        );
        assert_eq!(numbered, 1, "the session has its number");
    }
    seat
}

/// What `caller`'s hooks send, where `own` are the headers of the run that owns `session_id`.
fn hook_headers(
    harness: &GatewayHarness,
    caller: Caller,
    mut own: Vec<(&'static str, String)>,
    session_id: &str,
) -> Vec<(&'static str, String)> {
    let named = match caller {
        // Any of the run's headers beside this key is refused, so an unspawned caller sends none.
        Caller::Unspawned => return vec![("x-gobby-break-glass", harness.break_glass())],
        Caller::Run => return own,
        Caller::RunWithoutSession => None,
        Caller::RunOfOtherSession => Some(harness.session_credential(SEED_PROJECT_ID).session_id),
        Caller::RunByNumber => {
            let numbered = harness.execute(
                "UPDATE sessions SET seq_num = $2 WHERE id = $1::text::uuid",
                &[&session_id, &SESSION_NUMBER],
            );
            assert_eq!(numbered, 1, "the session has its number");
            Some(format!("#{SESSION_NUMBER}"))
        }
    };
    own.retain(|(name, _)| *name != "x-gobby-session-id");
    own.extend(named.map(|named| ("x-gobby-session-id", named)));
    own
}

/// Puts `obstacle` in the way of `seat`'s activation. A lock lasts until the client is dropped.
fn obstruct(harness: &GatewayHarness, obstacle: Obstacle, seat: &Seat) -> Option<postgres::Client> {
    let run_id = seat.run_id.as_deref().unwrap_or_default();
    let changed = match obstacle {
        Obstacle::None => return None,
        Obstacle::NoRun => harness.execute(
            "UPDATE sessions SET agent_run_id = NULL WHERE id = $1::text::uuid",
            &[&seat.session_id],
        ),
        Obstacle::OtherMachine => harness.execute(
            "WITH other AS (
                 INSERT INTO machines (id, owner_user_id)
                 SELECT gen_random_uuid(), owner_user_id FROM machines WHERE id = $2::text::uuid
                 RETURNING id
             )
             UPDATE agent_runs SET machine_id = other.id FROM other
             WHERE agent_runs.id = $1::text::uuid",
            &[&run_id, &SEED_MACHINE_ID],
        ),
        Obstacle::OtherChild => {
            let other = harness.session_credential(SEED_PROJECT_ID).session_id;
            harness.execute(
                "UPDATE agent_runs SET child_session_id = $2::text::uuid
                 WHERE id = $1::text::uuid",
                &[&run_id, &other],
            )
        }
        Obstacle::RunLocked | Obstacle::SessionLocked => {
            let (begin, lock, id) = if obstacle == Obstacle::RunLocked {
                let lock = "SELECT 1 FROM agent_runs WHERE id = $1::text::uuid FOR UPDATE";
                ("BEGIN", lock, run_id)
            } else {
                let lock = "SELECT 1 FROM sessions WHERE id = $1::text::uuid FOR UPDATE";
                (SESSION_LOCK, lock, seat.session_id.as_str())
            };
            let mut client = harness.connect();
            client.batch_execute(begin).expect("open the lock holder");
            client.query_one(lock, &[&id]).expect("lock the row");
            return Some(client);
        }
    };
    assert_eq!(changed, 1, "the obstacle changed its row");
    None
}

/// Sends `seat`'s blocked call through `door` and notes every difference from `want`.
fn check(
    harness: &GatewayHarness,
    seat: &Seat,
    door: Door,
    want: Want,
    label: &str,
    wrong: &mut Vec<String>,
) {
    let started = Instant::now();
    let (ran, status, answer, text) = match door {
        Door::Gateway => {
            let (handled, (status, answer)) = gateway_call(harness, seat, label);
            let text = answer["error"].as_str().unwrap_or_default().to_owned();
            (handled != 0, status, answer, text)
        }
        Door::Hook => {
            let (status, answer) = hook(harness, seat, "PreToolUse", label);
            let text = answer["reason"].as_str().unwrap_or_default().to_owned();
            let ran = status == 200 && answer["decision"] != "block";
            (ran, status, answer, text)
        }
    };
    let elapsed = started.elapsed();
    let unavailable = match door {
        Door::Gateway => {
            text.contains("policy evaluation unavailable")
                || (seat.invalid_definition && text.contains("DefinitionsUnavailable"))
                || (seat.mismatched_run && matches!(status, 401 | 403))
        }
        Door::Hook => text.contains("blocking tool call for safety"),
    };
    let reply = Reply {
        ran,
        unavailable,
        status,
        answer,
        text,
        elapsed,
    };
    judge(harness, seat, want, label, &reply, wrong);
}

/// What one tool call met.
struct Reply {
    ran: bool,
    /// Refused because the block list is unknown, which a retry may change.
    unavailable: bool,
    status: u16,
    answer: Value,
    text: String,
    elapsed: Duration,
}

/// Notes every difference of `reply`, and of what `seat`'s session stores now, from `want`.
fn judge(
    harness: &GatewayHarness,
    seat: &Seat,
    want: Want,
    label: &str,
    reply: &Reply,
    wrong: &mut Vec<String>,
) {
    let Reply {
        ran,
        unavailable,
        status,
        answer,
        text,
        elapsed,
    } = reply;
    let (ran, unavailable, elapsed) = (*ran, *unavailable, elapsed.as_millis());
    let stored = harness.stored_variable(&seat.session_id, BLOCK_LIST);
    let stored_tools = harness.stored_variable(&seat.session_id, BLOCKED_TOOLS);
    let completed = harness.stored_variable(&seat.session_id, COMPLETED) == Some(json!(true));
    println!(
        "block list: {label} session={} want={want:?} ran={ran} status={status} \
         elapsed_ms={elapsed} completed={completed} stored={stored:?} tools={stored_tools:?} \
         {answer}",
        seat.session_id
    );
    let nothing_stored = stored.is_none() && stored_tools.is_none() && !completed;
    let met = match want {
        Want::Enforced => {
            let refusal = format!("[agent-enforcement:{}]", seat.definition);
            !ran && text.contains(&refusal)
                && stored == Some(json!([format!("{RECORDING_SERVER}:{RECORDING_TOOL}")]))
        }
        Want::Held => !ran && unavailable && nothing_stored,
        Want::Refused => !ran && nothing_stored,
        Want::NotAdmitted => matches!(status, 401 | 403) && nothing_stored,
        Want::MissingRun => {
            let refusal = json!({"detail": "Missing agent run identity"});
            !ran && *status == 403 && *answer == refusal && nothing_stored
        }
        Want::Runs => ran,
        Want::Recorded => true,
    };
    if !met {
        wrong.push(format!(
            "{label}: want {want:?}, ran={ran} status={status} completed={completed} \
             stored={stored:?} tools={stored_tools:?} {text}"
        ));
    }
}

/// Notes a stored folder or write access after the folder was refused, and, where the call runs,
/// any stored block list but the definition's own.
fn check_refused_folder(
    harness: &GatewayHarness,
    seat: &Seat,
    definition: Definition,
    want: Want,
    label: &str,
    wrong: &mut Vec<String>,
) {
    let stored = |name: &str| {
        harness
            .stored_variable(&seat.session_id, name)
            .unwrap_or_default()
    };
    let folder = stored("_agent_workspace_dir");
    let persistent = stored("_agent_workspace_persistent");
    if !folder.is_null() || persistent == true {
        wrong.push(format!(
            "{label}: stored folder={folder} persistent={persistent}"
        ));
    }
    let list = stored(BLOCK_LIST);
    if want == Want::Runs && list != json!([definition.blocked()]) {
        wrong.push(format!(
            "{label}: the call ran under the stored list {list}"
        ));
    }
}

/// Calls the blocked tool through the gateway. Answers how often the tool ran, and the reply.
fn gateway_call(harness: &GatewayHarness, seat: &Seat, label: &str) -> (usize, (u16, Value)) {
    let handled = harness.recorded_calls().len();
    let headers = with(seat.headers.clone(), "x-gobby-call-id", label);
    let answer = post(harness, CALL_PATH, &headers, &tool_call());
    (harness.recorded_calls().len() - handled, answer)
}

/// Delivers the provider's `event` for the same call.
fn hook(harness: &GatewayHarness, seat: &Seat, event: &str, label: &str) -> (u16, Value) {
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let id = format!("{label}-{event}").to_lowercase();
    let body = crate::hooks_ingress::delivery(
        "codex",
        event,
        json!({
            "hook_event_name": event,
            "session_id": format!("external-{}", seat.session_id),
            "cwd": checkout.path(),
            "machine_id": SEED_MACHINE_ID,
            "turn_id": format!("turn-{label}"),
            "prompt": "Synthetic prompt.",
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": tool_call(),
            "tool_use_id": id,
        }),
    );
    let envelope = format!("n-1767225600000-{id}");
    let headers = with(seat.hook_headers.clone(), "x-gobby-envelope-id", &envelope);
    post(harness, "/api/hooks/execute", &headers, &body)
}

fn tool_call() -> Value {
    json!({
        "server_name": RECORDING_SERVER,
        "tool_name": RECORDING_TOOL,
        "arguments": {"payload": "blocked"},
    })
}
