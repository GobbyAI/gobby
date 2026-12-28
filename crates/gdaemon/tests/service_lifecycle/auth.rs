//! Hook authentication across the admission gate: the real front door and the real backend
//! answer each credential case's marked hook POST while the generation is pending exactly as
//! they answer the same unmarked POST once it is open, on status, code and dispatch count.
//! Both answers are checked against the case's expected result.
//!
//! The cases are the backend authentication cases of
//! `tests/servers/test_hook_auth_replay_marker.py`, with their credentials seeded the same way
//! against the daemon's own signing key, break-glass file and database. A case refused only for
//! its route is sent once the generation is open, since the pending gate only admits marked
//! hook replay writes.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::bootstrap::{RouteBackend, read_hub_database_bootstrap_file};
use gobby_core::hook_ledger::Ledger;
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_test_support::full_daemon::{FullDaemon, SeedContext};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::super::common::barrier_fault::FenceLatch;
use super::wakes::{enqueue, envelope_id, notification, now_ms, pre_tool_use};
use super::{
    BOOTED, Case, GDAEMON, REPO_ROOT, WAIT, admission_state, boots, checkout_python,
    classification_waits, gated, held, hold_classification, home_of, json_lines, release,
    run_wake_seed, rust_serve, seed, test_hub, wait_open, wait_until,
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
/// The wait after a batch of sends before its dispatches are counted. The hook route records an
/// execution before it answers, so this only covers a late write of the record.
const SETTLE: Duration = Duration::from_secs(2);

/// The credentials one leg's cases present, seeded after that leg's daemon started.
pub(super) struct Credentials {
    operator_key: String,
    user_id: String,
    bearer: String,
    run_id: String,
    inactive_bearer: String,
    inactive_run_id: String,
    /// The registered session's provider id, which every hook body names.
    pub(super) external_id: String,
    pub(super) session_id: String,
    project_id: String,
    session_cookie: String,
    break_glass: String,
    browser_cookie: String,
}

pub(super) type Headers = Vec<(&'static str, String)>;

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

pub(super) fn live_agent(credentials: &Credentials) -> Headers {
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
/// envelope id with the status and body.
fn send(
    daemon: &FullDaemon,
    case: &AuthCase,
    credentials: &Credentials,
    marked: bool,
) -> (String, u16, Value) {
    let id = envelope_id(now_ms());
    let mut headers = (case.headers)(credentials);
    headers.push((ENVELOPE_HEADER, id.clone()));
    if marked {
        headers.push((MARKER, "1".to_owned()));
    }
    let envelope = pre_tool_use(daemon, &credentials.external_id);
    let (status, body) = send_raw(daemon, case.path, &headers, &envelope)
        .unwrap_or_else(|| panic!("the {} case's POST completed", case.name));
    (id, status, body)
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
    native: bool,
) -> Vec<Answer> {
    let sent: Vec<_> = cases
        .iter()
        .map(|case| send(daemon, case, credentials, marked))
        .collect();
    std::thread::sleep(SETTLE);
    let home = home_of(daemon);
    let ledger = Ledger::new(home.join("hooks/inbox"));
    let runtime = tokio::runtime::Runtime::new().expect("read the terminal ledger");
    sent.into_iter()
        .map(|(id, status, body)| {
            let python = dispatches_of(&home, &id);
            let dispatches = if native {
                assert_eq!(python, 0, "the Native hook never dispatched in Python");
                let settled = runtime
                    .block_on(ledger.terminal_response(&id, None))
                    .expect("read the terminal hook response");
                if let Some(response) = &settled {
                    assert_eq!(*response, body, "the terminal answer matches the POST");
                }
                usize::from(settled.is_some())
            } else {
                python
            };
            Answer {
                status,
                code: body["code"].as_str().map(str::to_owned),
                dispatches,
            }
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
pub(super) fn credentials(daemon: &FullDaemon) -> Credentials {
    credentials_for(daemon, "claude", "0")
}

pub(super) fn credentials_for(daemon: &FullDaemon, provider: &str, depth: &str) -> Credentials {
    let seeded = run_wake_seed(
        &checkout_python(),
        &home_of(daemon),
        &["credentials", provider, depth],
    )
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

pub(super) fn native_hooks(home: &Path) -> bool {
    let bootstrap = read_hub_database_bootstrap_file(&home.join("bootstrap.yaml"))
        .expect("read the fixture's hook backend")
        .expect("the fixture has a bootstrap file");
    activation_plan(FAMILIES, &bootstrap.front_door.routes)
        .iter()
        .any(|entry| entry.family.name() == HOOKS_FAMILY && entry.backend == RouteBackend::Native)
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

/// What the Rust leg answered: each pending case's marked POST and every case's unmarked POST.
struct RustLeg {
    pending: Vec<Answer>,
    open: Vec<Answer>,
}

/// A dedicated fixture connection owns the row lock. Dropping it closes the transaction on
/// any early return, including a panic before the observed wait can be released explicitly.
pub(super) struct DrainLatch {
    locker: postgres::Client,
    witness: postgres::Client,
    locker_pid: i32,
    /// The latched envelope's id.
    pub(super) id: String,
}

impl DrainLatch {
    pub(super) fn seed(context: &SeedContext<'_>) -> Result<Self, String> {
        Self::arm(
            context.python,
            context.home,
            context.database_url,
            context.project_dir,
        )
    }

    /// Arms the latch against a running daemon. The envelope's stamp is now, so only a
    /// generation that binds after this call counts it as pre-bind residue.
    pub(super) fn after_start(daemon: &FullDaemon) -> Self {
        let home = home_of(daemon);
        let database_url = std::fs::read_to_string(home.join(super::DATABASE_URL_FILE))
            .expect("read the fixture's database URL");
        Self::arm(
            &checkout_python(),
            &home,
            database_url.trim(),
            &daemon.home().join("project"),
        )
        .expect("arm the fixture drain latch")
    }

    fn arm(
        python: &Path,
        home: &Path,
        database_url: &str,
        project_dir: &Path,
    ) -> Result<Self, String> {
        let external = uuid::Uuid::new_v4().to_string();
        let seeded = run_wake_seed(python, home, &["session", &external])?;
        let session = text(&seeded, "session_id");
        let connect = || {
            gobby_core::postgres::connect_readwrite_without_grant(database_url)
                .map_err(|_| "connect to the isolated fixture database".to_owned())
        };
        let mut locker = connect()?;
        let witness = connect()?;
        let locker_pid = locker
            .query_one("SELECT pg_backend_pid()", &[])
            .map_err(|_| "read the fixture lock owner's pid".to_owned())?
            .get(0);
        locker
            .batch_execute("BEGIN")
            .map_err(|_| "start the fixture lock transaction".to_owned())?;
        locker
            .query_one(
                "SELECT 1 FROM sessions WHERE id::text = $1 FOR UPDATE",
                &[&session],
            )
            .map_err(|_| "lock the fixture's session row".to_owned())?;
        let id = envelope_id(now_ms());
        let mut envelope = notification(home);
        envelope["enqueued_at"] = json!(chrono::Utc::now().to_rfc3339());
        envelope["input_data"]["session_id"] = json!(external);
        envelope["input_data"]["cwd"] = json!(project_dir);
        envelope["headers"]["X-Gobby-Session-Id"] = json!(session);
        enqueue(home, &id, &envelope);
        Ok(Self {
            locker,
            witness,
            locker_pid,
            id,
        })
    }

    /// Whether a drain waited on the latched row while the latch's hook was still spooled.
    pub(super) fn parked(&mut self, daemon: &FullDaemon) -> bool {
        let waited = wait_until(WAIT, || {
            self.witness
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity\n                     WHERE wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&self.locker_pid],
                )
                .expect("observe the isolated drain's row lock wait")
                .get(0)
        });
        let spooled = home_of(daemon)
            .join("hooks/inbox")
            .join(format!("{}.json", self.id));
        waited && spooled.exists()
    }

    /// Ends the lock transaction; the latched drain goes on.
    pub(super) fn release(mut self) {
        self.locker
            .batch_execute("ROLLBACK")
            .expect("release the fixture row");
    }

    fn wait_and_release(mut self, daemon: &FullDaemon) -> String {
        let parked = self.parked(daemon);
        let id = self.id.clone();
        self.release();
        let state = admission_state(daemon);
        assert!(
            parked,
            "the Native barrier waited on the spooled hook's row"
        );
        assert_eq!(state.as_deref(), Some("pending"));
        id
    }
}

fn hook_headers_only(
    daemon: &FullDaemon,
    credentials: &Credentials,
    id: &str,
    body: &str,
    marked: bool,
) -> std::io::BufReader<std::net::TcpStream> {
    use std::io::Write;

    let endpoint = daemon.front_door();
    let address = endpoint
        .strip_prefix("http://")
        .expect("loopback HTTP endpoint");
    let mut stream = std::net::TcpStream::connect(address).expect("connect to fixture");
    stream
        .set_read_timeout(Some(WAIT))
        .expect("bound fixture reads");
    write!(
        stream,
        "POST {HOOK_PATH} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\
         Expect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         {ENVELOPE_HEADER}: {id}\r\n",
        body.len(),
    )
    .expect("send hook request headers");
    for (name, value) in live_agent(credentials) {
        write!(stream, "{name}: {value}\r\n").expect("send fixture credentials");
    }
    if marked {
        write!(stream, "{MARKER}: 1\r\n").expect("send replay marker");
    }
    stream.write_all(b"\r\n").expect("finish hook headers");
    std::io::BufReader::new(stream)
}

fn read_status(stream: &mut impl std::io::BufRead) -> u16 {
    let mut line = String::new();
    stream.read_line(&mut line).expect("fixture replied");
    let status = line
        .split_whitespace()
        .nth(1)
        .expect("HTTP status")
        .parse()
        .expect("status code");
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).expect("HTTP headers"), 0);
        if line == "\r\n" {
            return status;
        }
    }
}

fn assert_open_mailbox_is_independent_of_replay_header(daemon: &FullDaemon) {
    for marker in [None, Some("0"), Some("1")] {
        let credentials = credentials(daemon);
        let seed = super::wakes::seed_command(daemon, &["message", &credentials.session_id]);
        let message = seed["message_id"].as_str().expect("fixture message id");
        let envelope = pre_tool_use(daemon, &credentials.external_id);
        let id = envelope_id(now_ms());
        let mut headers = live_agent(&credentials);
        headers.push((ENVELOPE_HEADER, id.clone()));
        if let Some(value) = marker {
            headers.push((MARKER, value.to_owned()));
        }
        let (status, response) =
            send_raw(daemon, HOOK_PATH, &headers, &envelope).expect("the Open hook answered");
        assert_eq!(status, 200);
        assert!(
            response["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .is_some_and(|text| text.contains(message)),
            "Open carried mailbox text with replay header {marker:?}"
        );
        assert_eq!(
            response["_gobby_delivery_receipt"]["original_envelope_id"],
            id
        );
    }
}

fn rust_leg(cases: &[AuthCase]) -> RustLeg {
    let latch = Arc::new(Mutex::new(None::<(DrainLatch, FenceLatch)>));
    let seeded_latch = Arc::clone(&latch);
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(AUTH_BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(move |context| {
            let key = seed(Case {
                directives: json!({"hold": {"step": DRAIN}}),
                ..Case::default()
            })(context)?;
            let bootstrap = read_hub_database_bootstrap_file(&context.home.join("bootstrap.yaml"))
                .map_err(|_| "read the fixture's hook backend".to_owned())?
                .ok_or_else(|| "the fixture has no bootstrap file".to_owned())?;
            let native = activation_plan(FAMILIES, &bootstrap.front_door.routes)
                .iter()
                .any(|entry| {
                    entry.family.name() == HOOKS_FAMILY && entry.backend == RouteBackend::Native
                });
            if native {
                *seeded_latch.lock().expect("fixture latch") =
                    Some((DrainLatch::seed(context)?, hold_classification(context)?));
            }
            Ok(key)
        })
        .start()
        .expect("the Rust-mode daemon starts with the service auth bootstrap");
    let home = home_of(&daemon);
    let latch = latch.lock().expect("fixture latch").take();
    let native = latch.is_some();
    let (seed_id, mut fence) = match latch {
        Some((drain, fence)) => (Some(drain.wait_and_release(&daemon)), Some(fence)),
        None => (None, None),
    };
    let reached = match fence.as_mut() {
        // The wait also proves that the drain timed out, on the unresolved run's envelope.
        Some(fence) => classification_waits(fence),
        None => wait_until(WAIT, || held(&home, 1, DRAIN).exists()),
    };
    assert!(reached, "the generation reached its held recovery step");
    if let Some(id) = seed_id {
        let ledger = Ledger::new(home.join("hooks/inbox"));
        let settled = tokio::runtime::Runtime::new()
            .expect("read the drain settlement")
            .block_on(ledger.is_processed(&id))
            .expect("read the seed's terminal record");
        assert!(
            settled,
            "the Native drain settled the seed before classification"
        );
        assert_eq!(dispatches_of(&home, &id), 0);
    }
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
    let pending = answers(&daemon, &pending_cases, &credentials, true, native);
    let slow = native.then(|| {
        use std::io::Read;

        let message = super::wakes::seed_command(&daemon, &["message", &credentials.session_id]);
        let envelope = pre_tool_use(&daemon, &credentials.external_id).to_string();
        let fresh = envelope_id(now_ms());
        let mut refused = hook_headers_only(&daemon, &credentials, &fresh, &envelope, false);
        assert_eq!(
            read_status(&mut refused),
            503,
            "fresh Pending hook got no interim response"
        );
        let mut refusal = String::new();
        refused
            .read_to_string(&mut refusal)
            .expect("read gate response");
        assert!(!refusal.contains("_gobby_delivery_receipt"));
        let ledger = Ledger::new(home.join("hooks/inbox"));
        assert!(
            !tokio::runtime::Runtime::new()
                .expect("read fixture ledger")
                .block_on(ledger.is_processed(&fresh))
                .expect("read refused envelope state")
        );
        let mut delayed = hook_headers_only(
            &daemon,
            &credentials,
            &envelope_id(now_ms()),
            &envelope,
            true,
        );
        assert_eq!(
            read_status(&mut delayed),
            100,
            "the gate admitted the marked headers while Pending"
        );
        (delayed, envelope, message)
    });
    let after = admission_state(&daemon);
    let boots_while_pending = boots(&home);
    match fence {
        Some(fence) => fence.release(),
        None => release(&home, 1, DRAIN),
    }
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
    if let Some((mut delayed, envelope, message)) = slow {
        use std::io::{Read, Write};

        delayed
            .get_mut()
            .write_all(envelope.as_bytes())
            .expect("finish marked hook body after Open");
        assert_eq!(read_status(&mut delayed), 200);
        let mut response = String::new();
        delayed
            .read_to_string(&mut response)
            .expect("read late hook result");
        let id = message["message_id"].as_str().expect("fixture message id");
        assert!(
            !response.contains(id),
            "Pending-admitted hook carried no mailbox text"
        );
        assert!(
            !response.contains("_gobby_delivery_receipt"),
            "Pending-admitted fixture hook prepared no receipt"
        );
        let (answer, receipt) = super::wakes::deliver_for_session(
            &daemon,
            &credentials.external_id,
            Some(&credentials),
        );
        let (status, answer) = answer.expect("the Open hook answered");
        assert_eq!(status, 200);
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("Open rendered the pending message");
        assert_eq!(context.matches(id).count(), 1);
        assert!(
            receipt.is_some(),
            "the Pending admission left the message available to reserve"
        );
        assert_open_mailbox_is_independent_of_replay_header(&daemon);
    }
    let run = run_status(&daemon, &credentials.run_id);
    let all: Vec<&AuthCase> = cases.iter().collect();
    let open = answers(&daemon, &all, &credentials, false, native);
    if pending
        .iter()
        .chain(&open)
        .any(|answer| answer.code.as_deref() == Some("claimant_unverified"))
    {
        let logs = home_of(&daemon).join("logs");
        let known_classes = [
            "incomplete_scan",
            "no_owner",
            "several_owners",
            "start_unread",
            "owner_changed",
            "claimant_unread",
        ];
        for name in ["errors.log", "daemon_error.log"] {
            let log = std::fs::read_to_string(logs.join(name)).unwrap_or_default();
            let classes: Vec<_> = log
                .lines()
                .filter(|line| {
                    line.contains("could not prove the socket peer")
                        || line.contains("could not read the socket peer's CLI")
                })
                .filter_map(|line| known_classes.iter().find(|class| line.contains(**class)))
                .rev()
                .take(8)
                .collect();
            println!("service auth socket proof ({name}): {classes:?}");
        }
    }
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    println!("service auth: the seeded agent run's status once open: {run}");
    RustLeg { pending, open }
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

/// Each credential case's available pending and open answers match its expected status, code
/// and dispatch count.
#[test]
fn a_marked_hook_post_while_pending_is_answered_as_the_unmarked_one_once_open() {
    let Some(_url) = test_hub() else { return };
    let cases = cases();
    let rust = rust_leg(&cases);
    println!("service auth Rust leg, pending: {:?}", rust.pending);
    println!("service auth Rust leg, open: {:?}", rust.open);
    let mut pending = rust.pending.iter();
    let mut table = Vec::new();
    let mut disagreements = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let pending_answer = if case.pending { pending.next() } else { None };
        let open = &rust.open[index];
        table.push(format!(
            "{}: pending {}; open {}",
            case.name,
            shown(pending_answer),
            shown(Some(open)),
        ));
        let mut observed = pending_answer.into_iter().chain([open]);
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
