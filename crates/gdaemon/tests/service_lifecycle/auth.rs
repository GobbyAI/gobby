//! Hook authentication across the admission gate: the real front door and the real backend
//! answer each credential case's marked hook POST while the generation is pending exactly as
//! they answer the same unmarked POST once it is open, on status, code and dispatch count, and
//! both answers match the same request through a Python-leg start, which has no gate.
//!
//! The cases are the backend authentication cases of
//! `tests/servers/test_hook_auth_replay_marker.py`, with their credentials seeded the same way
//! against the daemon's own signing key, break-glass file and database. A case refused only for
//! its route is sent once the generation is open and to the Python leg, since the gate refuses
//! every write but the marked hook replay while pending.

use std::path::Path;
use std::time::Duration;

use gobby_test_support::full_daemon::FullDaemon;
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::wakes::{envelope_id, now_ms, pre_tool_use};
use super::{
    BOOTED, BOOTSTRAP, Case, GDAEMON, REPO_ROOT, WAIT, admission_state, boots, checkout_python,
    gated, get, held, home_of, json_lines, python_serve, release, run_wake_seed, rust_serve, seed,
    test_hub, wait_open, wait_until,
};

/// The Rust leg's backend script: the lifecycle bootstrap plus an in-worker browser-session mint.
const AUTH_BOOTSTRAP: &str = "tests/e2e/service_auth_bootstrap.py";
const MINT_REQUEST: &str = "service-auth-mint.json";
const MINTED: &str = "service-auth-browser-cookie";
const MINT_FAILED: &str = "service-auth-mint-failed";
const DISPATCHES: &str = "service-dispatches.jsonl";
/// The recovery slot the pending generation is held at: the barrier drain.
const DRAIN: &str = "hook_inbox_drain";
const HOOK_PATH: &str = "/api/hooks/execute";
const CLAIM_PATH: &str = "/api/tasks/synthetic-task/claim";
const MARKER: &str = "X-Gobby-Hook-Replay";
const ENVELOPE_HEADER: &str = "X-Gobby-Envelope-Id";
const BREAK_GLASS_HEADER: &str = "X-Gobby-Break-Glass";
const SIGN_IN_LINK: &str = "/api/auth/sign-in-link";
/// The wait after a batch of sends before its dispatches are counted. The hook route records an
/// execution before it answers, so this only covers a late write of the record.
const SETTLE: Duration = Duration::from_secs(2);

/// The credentials one leg's cases present, seeded after that leg's daemon started.
struct Credentials {
    operator_key: String,
    user_id: String,
    bearer: String,
    run_id: String,
    inactive_bearer: String,
    inactive_run_id: String,
    /// The registered session's provider id, which every hook body names.
    external_id: String,
    session_id: String,
    project_id: String,
    session_cookie: String,
    break_glass: String,
    browser_cookie: String,
}

type Headers = Vec<(&'static str, String)>;

/// One credential case: its path, its headers, whether it is sent while pending, and the answer
/// every leg must give it.
struct AuthCase {
    name: &'static str,
    path: &'static str,
    headers: fn(&Credentials) -> Headers,
    /// False for a case refused only for its route, which is not the replay path.
    pending: bool,
    expected: Answer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    status: u16,
    code: Option<String>,
    dispatches: usize,
}

fn answer(status: u16, code: Option<&str>, dispatches: usize) -> Answer {
    Answer {
        status,
        code: code.map(str::to_owned),
        dispatches,
    }
}

/// An agent's headers for the run `run_id` and its bearer, as the backend tests build them.
fn agent_headers(credentials: &Credentials, bearer: &str, run_id: &str) -> Headers {
    vec![
        ("Authorization", format!("Bearer {bearer}")),
        ("X-Gobby-Caller-Project-Id", credentials.project_id.clone()),
        ("X-Gobby-Session-Id", credentials.session_id.clone()),
        ("X-Gobby-Agent-Run-Id", run_id.to_owned()),
    ]
}

fn live_agent(credentials: &Credentials) -> Headers {
    agent_headers(credentials, &credentials.bearer, &credentials.run_id)
}

fn cookie(value: &str) -> Headers {
    vec![("Cookie", format!("gobby_session={value}"))]
}

/// The backend tests' case list. Its verified front-door identity is here the one the front door
/// itself resolves from the operator's API key, because the front door removes a client's own
/// identity and proof headers before it authenticates.
fn cases() -> Vec<AuthCase> {
    vec![
        AuthCase {
            name: "break-glass",
            path: HOOK_PATH,
            headers: |c| vec![(BREAK_GLASS_HEADER, c.break_glass.clone())],
            pending: true,
            expected: answer(200, None, 1),
        },
        AuthCase {
            name: "front-door identity",
            path: HOOK_PATH,
            headers: |c| vec![("Authorization", format!("Bearer {}", c.operator_key))],
            pending: true,
            expected: answer(200, None, 1),
        },
        AuthCase {
            name: "agent bearer",
            path: HOOK_PATH,
            headers: live_agent,
            pending: true,
            expected: answer(200, None, 1),
        },
        AuthCase {
            name: "session cookie",
            path: HOOK_PATH,
            headers: |c| cookie(&c.session_cookie),
            pending: true,
            expected: answer(200, None, 1),
        },
        AuthCase {
            name: "no credential",
            path: HOOK_PATH,
            headers: |_| Vec::new(),
            pending: true,
            expected: answer(401, Some("missing_auth"), 0),
        },
        AuthCase {
            name: "bare bearer",
            path: HOOK_PATH,
            headers: |_| vec![("Authorization", "Bearer".to_owned())],
            pending: true,
            expected: answer(401, Some("missing_auth"), 0),
        },
        AuthCase {
            name: "non-capability bearer",
            path: HOOK_PATH,
            headers: |_| {
                vec![(
                    "Authorization",
                    "Bearer synthetic-not-a-capability".to_owned(),
                )]
            },
            pending: true,
            // 0.9.0's front door forwards a bearer it cannot parse, and Python refuses it.
            expected: answer(401, Some("invalid_token"), 0),
        },
        AuthCase {
            name: "forged capability",
            path: HOOK_PATH,
            headers: |_| {
                vec![(
                    "Authorization",
                    "Bearer gobby-agent-v1.e30.c3ludGhldGlj".to_owned(),
                )]
            },
            pending: true,
            expected: answer(401, Some("capability_invalid"), 0),
        },
        AuthCase {
            name: "bad cookie",
            path: HOOK_PATH,
            headers: |_| cookie("synthetic-wrong-token"),
            pending: true,
            expected: answer(401, Some("session_invalid"), 0),
        },
        AuthCase {
            name: "route not permitted",
            path: CLAIM_PATH,
            headers: live_agent,
            pending: false,
            expected: answer(401, Some("route_not_permitted"), 0),
        },
        AuthCase {
            name: "identity mismatch",
            path: HOOK_PATH,
            headers: |c| {
                let mut headers = live_agent(c);
                headers.retain(|(name, _)| *name != "X-Gobby-Session-Id");
                headers.push(("X-Gobby-Session-Id", "synthetic-other-session".to_owned()));
                headers
            },
            pending: true,
            expected: answer(401, Some("identity_mismatch"), 0),
        },
        AuthCase {
            name: "run inactive",
            path: HOOK_PATH,
            headers: |c| agent_headers(c, &c.inactive_bearer, &c.inactive_run_id),
            pending: true,
            expected: answer(401, Some("run_inactive"), 0),
        },
        AuthCase {
            name: "browser cookie",
            path: HOOK_PATH,
            headers: |c| cookie(&c.browser_cookie),
            pending: true,
            expected: answer(403, Some("browser_authority_refused"), 0),
        },
        AuthCase {
            name: "break-glass with a session selector",
            path: HOOK_PATH,
            headers: |c| {
                vec![
                    (BREAK_GLASS_HEADER, c.break_glass.clone()),
                    ("X-Gobby-Session-Id", c.session_id.clone()),
                ]
            },
            pending: true,
            expected: answer(403, Some("session_requires_bound_credential"), 0),
        },
    ]
}

/// A POST with `headers` and `body`: its status and JSON body; `None` when it did not complete.
fn send_raw(
    daemon: &FullDaemon,
    path: &str,
    headers: &[(&str, String)],
    body: &Value,
) -> Option<(u16, Value)> {
    let url = format!("{}{path}", daemon.front_door());
    let mut request = agent().post(&url).set("Content-Type", "application/json");
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let response = match request.send_string(&body.to_string()) {
        Ok(response) => response,
        Err(error) => error.into_response()?,
    };
    let status = response.status();
    let body = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    Some((status, body))
}

/// One send of `case`: a fresh envelope id and a PreToolUse body, marked or not. Returns the
/// envelope id with the status and code.
fn send(
    daemon: &FullDaemon,
    case: &AuthCase,
    credentials: &Credentials,
    marked: bool,
) -> (String, u16, Option<String>) {
    let id = envelope_id(now_ms());
    let mut headers = (case.headers)(credentials);
    headers.push((ENVELOPE_HEADER, id.clone()));
    if marked {
        headers.push((MARKER, "1".to_owned()));
    }
    let envelope = pre_tool_use(daemon, &credentials.external_id);
    let (status, body) = send_raw(daemon, case.path, &headers, &envelope)
        .unwrap_or_else(|| panic!("the {} case's POST completed", case.name));
    let code = body["code"].as_str().map(str::to_owned);
    (id, status, code)
}

/// The hook route's executions of envelope `id`.
fn dispatches_of(home: &Path, id: &str) -> usize {
    json_lines(home, DISPATCHES)
        .iter()
        .filter(|record| record["envelope_id"] == json!(id) && record["executed"] == json!(true))
        .count()
}

/// Sends each case once, then counts each send's dispatches after the settle.
fn answers(
    daemon: &FullDaemon,
    cases: &[&AuthCase],
    credentials: &Credentials,
    marked: bool,
) -> Vec<Answer> {
    let sent: Vec<_> = cases
        .iter()
        .map(|case| send(daemon, case, credentials, marked))
        .collect();
    std::thread::sleep(SETTLE);
    let home = home_of(daemon);
    sent.into_iter()
        .map(|(id, status, code)| Answer {
            status,
            code,
            dispatches: dispatches_of(&home, &id),
        })
        .collect()
}

fn text(value: &Value, field: &str) -> String {
    value[field]
        .as_str()
        .unwrap_or_else(|| panic!("the credentials name {field}: {value}"))
        .to_owned()
}

/// Seeds the credentials against the running daemon's home; the browser cookie is minted later.
fn credentials(daemon: &FullDaemon) -> Credentials {
    let seeded = run_wake_seed(&checkout_python(), &home_of(daemon), &["credentials"])
        .expect("the credentials seed runs");
    Credentials {
        operator_key: daemon.operator_key().to_owned(),
        user_id: text(&seeded, "user_id"),
        bearer: text(&seeded, "bearer"),
        run_id: text(&seeded, "run_id"),
        inactive_bearer: text(&seeded, "inactive_bearer"),
        inactive_run_id: text(&seeded, "inactive_run_id"),
        external_id: text(&seeded, "external_id"),
        session_id: text(&seeded, "session_id"),
        project_id: text(&seeded, "project_id"),
        session_cookie: text(&seeded, "session_cookie"),
        break_glass: text(&seeded, "break_glass"),
        browser_cookie: String::new(),
    }
}

fn run_status(daemon: &FullDaemon, run_id: &str) -> Value {
    run_wake_seed(&checkout_python(), &home_of(daemon), &["run-state", run_id])
        .expect("the run state reads")["status"]
        .clone()
}

/// Asks the pending worker to mint a browser session for the live agent bearer, in process.
fn mint_in_worker(daemon: &FullDaemon, credentials: &Credentials) -> String {
    let home = home_of(daemon);
    let request = json!({"bearer": credentials.bearer, "user_id": credentials.user_id});
    std::fs::write(home.join(MINT_REQUEST), request.to_string()).expect("ask for the mint");
    let finished = wait_until(WAIT, || {
        home.join(MINTED).exists() || home.join(MINT_FAILED).exists()
    });
    assert!(finished, "the worker answered the mint request");
    let failed = std::fs::read_to_string(home.join(MINT_FAILED)).ok();
    assert!(
        failed.is_none(),
        "the worker minted a browser session: {failed:?}"
    );
    std::fs::read_to_string(home.join(MINTED)).expect("read the minted cookie")
}

/// Mints a browser session through the daemon's sign-in link, as a managed caller does.
fn mint_through_sign_in(daemon: &FullDaemon, credentials: &Credentials) -> String {
    let minted = send_raw(daemon, SIGN_IN_LINK, &live_agent(credentials), &json!({}));
    let link = minted
        .as_ref()
        .filter(|(status, _)| *status == 200)
        .and_then(|(_, body)| body["url"].as_str())
        .unwrap_or_else(|| panic!("the sign-in link was minted: {minted:?}"))
        .to_owned();
    let query = link
        .split_once("/api/auth/sign-in?")
        .map(|(_, query)| query)
        .unwrap_or_else(|| panic!("the link names the sign-in route: {link}"));
    let url = format!("{}/api/auth/sign-in?{query}", daemon.front_door());
    let response = match agent().get(&url).call() {
        Ok(response) => response,
        Err(error) => error.into_response().expect("the sign-in answered"),
    };
    let status = response.status();
    response
        .all("set-cookie")
        .into_iter()
        .find_map(|header| header.strip_prefix("gobby_session="))
        .and_then(|rest| rest.split(';').next())
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("the sign-in ({status}) set the session cookie"))
}

/// What the Rust leg answered: each pending case's marked POST and every case's unmarked POST.
struct RustLeg {
    pending: Vec<Answer>,
    open: Vec<Answer>,
}

fn rust_leg(cases: &[AuthCase]) -> RustLeg {
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(AUTH_BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(seed(Case {
            directives: json!({"hold": {"step": DRAIN}}),
            ..Case::default()
        }))
        .start()
        .expect("the Rust-mode daemon starts with the service auth bootstrap");
    let home = home_of(&daemon);
    assert!(
        wait_until(WAIT, || held(&home, 1, DRAIN).exists()),
        "the generation reached its held barrier drain"
    );
    let mut credentials = credentials(&daemon);
    credentials.browser_cookie = mint_in_worker(&daemon, &credentials);
    let before = admission_state(&daemon);
    let unmarked_probe = send_raw(
        &daemon,
        HOOK_PATH,
        &[(
            "Authorization",
            format!("Bearer {}", credentials.operator_key),
        )],
        &json!({}),
    );
    let pending_cases: Vec<&AuthCase> = cases.iter().filter(|case| case.pending).collect();
    let pending = answers(&daemon, &pending_cases, &credentials, true);
    let after = admission_state(&daemon);
    let boots_while_pending = boots(&home);
    release(&home, 1, DRAIN);
    assert_eq!(
        (before.as_deref(), after.as_deref(), boots_while_pending),
        (Some("pending"), Some("pending"), 1),
        "the first generation stayed pending through the marked sends"
    );
    assert!(
        gated(&unmarked_probe),
        "an unmarked hook POST got the gate's 503 while pending: {unmarked_probe:?}"
    );
    assert!(wait_open(&daemon), "the generation opened");
    let run = run_status(&daemon, &credentials.run_id);
    let all: Vec<&AuthCase> = cases.iter().collect();
    let open = answers(&daemon, &all, &credentials, false);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    println!("service auth: the seeded agent run's status once open: {run}");
    RustLeg { pending, open }
}

/// Whether the startup-progress row reports the restart recovery done.
fn recovery_ended(daemon: &FullDaemon) -> bool {
    get(daemon, "/api/admin/startup-progress").is_some_and(|(status, body)| {
        status == 200 && body["restart_recovery_pending"] == json!(false)
    })
}

/// What the Python leg answered: every case marked, then every case unmarked.
struct PythonLeg {
    marked: Vec<Answer>,
    unmarked: Vec<Answer>,
}

fn python_leg(cases: &[AuthCase]) -> PythonLeg {
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&python_serve())
        .seed(seed(Case {
            python_leg: true,
            ..Case::default()
        }))
        .start()
        .expect("the Python-leg daemon starts with the service lifecycle bootstrap");
    assert!(
        wait_until(WAIT, || recovery_ended(&daemon)),
        "the Python leg's startup recovery ended"
    );
    let mut credentials = credentials(&daemon);
    credentials.browser_cookie = mint_through_sign_in(&daemon, &credentials);
    let all: Vec<&AuthCase> = cases.iter().collect();
    let marked = answers(&daemon, &all, &credentials, true);
    let unmarked = answers(&daemon, &all, &credentials, false);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    PythonLeg { marked, unmarked }
}

fn shown(answer: Option<&Answer>) -> String {
    answer.map_or_else(
        || "not sent".to_owned(),
        |answer| {
            format!(
                "{} {} dispatched {}",
                answer.status,
                answer.code.as_deref().unwrap_or("-"),
                answer.dispatches
            )
        },
    )
}

/// Each credential case's marked hook POST in a pending generation, its unmarked POST once the
/// generation is open, and both through the Python leg agree on status, code and dispatch count,
/// and on the answer the case is pinned to.
#[test]
fn a_marked_hook_post_while_pending_is_answered_as_the_unmarked_one_once_open() {
    let Some(_url) = test_hub() else { return };
    let cases = cases();
    let rust = rust_leg(&cases);
    println!("service auth Rust leg, pending: {:?}", rust.pending);
    println!("service auth Rust leg, open: {:?}", rust.open);
    let python = python_leg(&cases);
    let mut pending = rust.pending.iter();
    let mut table = Vec::new();
    let mut disagreements = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let pending_answer = if case.pending { pending.next() } else { None };
        let open = &rust.open[index];
        let oracle = &python.unmarked[index];
        let oracle_marked = &python.marked[index];
        table.push(format!(
            "{}: pending {}; open {}; oracle {}; oracle marked {}",
            case.name,
            shown(pending_answer),
            shown(Some(open)),
            shown(Some(oracle)),
            shown(Some(oracle_marked)),
        ));
        let mut observed = pending_answer
            .into_iter()
            .chain([open, oracle, oracle_marked]);
        if observed.any(|answer| *answer != case.expected) {
            disagreements.push(case.name);
        }
    }
    let table = table.join("\n");
    println!("service auth answers:\n{table}");
    assert!(
        disagreements.is_empty(),
        "these cases' answers disagree or miss their pin: {disagreements:?}\n{table}"
    );
}
