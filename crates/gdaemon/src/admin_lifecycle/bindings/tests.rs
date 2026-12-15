//! The admin port bindings against a scripted worker: its ops over R4's exchange and its HTTP
//! listener on loopback.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, COOKIE, HOST, LOCATION, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use bytes::Bytes;
use gobby_core::admission::{Admission, AgentClaims, Caller as Admitted};
use gobby_core::break_glass;
use gobby_core::route_family::RouteFamily;
use serde_json::json;
use tokio::sync::watch;

use super::*;
use crate::admin_lifecycle::admission::admit;
use crate::admin_lifecycle::ports::{AdminLifecyclePorts, SignedHeaders};
use crate::admin_lifecycle::tests::admission as worker_admission;
use crate::admin_lifecycle::tests::support::{
    Script, context, key, native_door, peer, ports, request, state,
};
use crate::admin_lifecycle::{AdminLifecycleFamily, RESTART_PATH};
use crate::front_door::FrontDoorState;
use crate::front_door::auth::authenticated_headers;
use crate::front_door::worker_admission::AdmissionState;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_exchange::UNADMITTED_BOUND;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, Rig, rig};

const BEARER: &str = "gobby-agent-v1.claims.mac";
const CREDENTIAL: &str = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdE";
const RUNS_PATH: &str = "/api/admin/cron/protected-runs";
const MIB: usize = 1024 * 1024;

fn ops(rig: &Rig) -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(Some(rig.ops.clone())).1)
}

fn detached() -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(None).1)
}

fn identity() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-gobby-caller-project-id", HeaderValue::from_static("p-1"));
    headers.insert("x-gobby-session-id", HeaderValue::from_static("s-1"));
    headers
}

fn managed_request() -> ManagedRequest {
    ManagedRequest {
        method: Method::POST,
        raw_path: RESTART_PATH.to_owned(),
        raw_query: Bytes::new(),
        body: Bytes::new(),
        signed: None,
        bearer: Some(BEARER.to_owned()),
        identity: identity(),
    }
}

/// The header pairs the op was sent.
fn sent_headers(params: &Value) -> Value {
    let text = params["headers"].as_str().unwrap_or("null");
    serde_json::from_str(text).expect("the op's headers are JSON text")
}

fn managed_ports(worker: &Rig) -> AdminLifecyclePorts {
    let (stop, _requests) = StopControl::new();
    let mut ports = ports(Arc::new(Script::default()), stop);
    ports.managed = Arc::new(WorkerManagedActivation::new(ops(worker)));
    ports
}

/// The claim's answer for a restart carrying `headers`, under `caller` as shared admission's
/// verdict.
async fn admit_restart(
    ports: &AdminLifecyclePorts,
    caller: Admitted,
    headers: &[(&'static str, &str)],
) -> Result<Caller, Box<Response<Body>>> {
    let state = state(peer(), context(Path::new(""), RunnerMode::Rust, None));
    let mut request = request(&format!("{RESTART_PATH}?reason=a%20b&x=%FF"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let (mut parts, body) = request.body(Body::empty()).unwrap().into_parts();
    parts.extensions.insert(Admission::Admitted(caller));
    admit(&state, ports, &parts, body).await
}

#[tokio::test(start_paused = true)]
async fn managed_binding_sends_bearer_and_identity_headers_only() {
    let admitted = json!({"admitted": true});
    let rig = rig([Answer::Reply(admitted.clone()), Answer::Reply(admitted)]);
    let ports = managed_ports(&rig);
    let bearer = format!("Bearer {BEARER}");
    let agent = Admitted::Agent(AgentClaims {
        kind: "agent_run".into(),
        session_id: "s-1".into(),
        project_id: "p-1".into(),
        machine_id: "m-1".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    let caller = admit_restart(
        &ports,
        agent,
        &[
            ("x-gobby-session-id", "s-1"),
            ("authorization", &bearer),
            ("cookie", "gobby_session=class-a; theme=dark"),
            (break_glass::HEADER, CREDENTIAL),
            ("x-gobby-front-door", "proof"),
            ("x-gobby-machine-id", "m-1"),
            ("x-gobby-caller-project-id", "p-1"),
        ],
    )
    .await;
    assert_eq!(caller.ok(), Some(Caller::Managed));
    let key = Admitted::ApiKey {
        user_id: "u-1".into(),
        machine_id: "m-1".into(),
        key_id: "k-1".into(),
    };
    let keyed = admit_restart(
        &ports,
        key,
        &[("x-gobby-key-id", "k-1"), ("authorization", &bearer)],
    )
    .await;
    assert_eq!(keyed.ok(), Some(Caller::Managed));

    let frames = rig.worker.frames();
    let (op, params) = &frames[0];
    assert_eq!(op, "admit_managed_activation");
    assert_eq!(
        sent_headers(params),
        json!([
            ["authorization", bearer],
            ["x-gobby-caller-project-id", "p-1"],
            ["x-gobby-session-id", "s-1"],
        ])
    );
    let mut params = params.clone();
    params.as_object_mut().unwrap().remove("headers");
    assert_eq!(
        params,
        json!({
            "method": "POST",
            "raw_path": RESTART_PATH,
            "query_string": "reason=a%20b&x=%FF",
            "body": "",
            "budget_ms": 4500,
        })
    );
    assert_eq!(
        sent_headers(&frames[1].1),
        json!([["authorization", bearer]])
    );
    assert_eq!(frames.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn managed_binding_sends_the_signed_form_byte_for_byte() {
    let rig = rig([Answer::Reply(json!({"admitted": true}))]);
    let port = WorkerManagedActivation::new(ops(&rig));
    let verdict = port
        .admit(ManagedRequest {
            raw_query: Bytes::from_static(b"q=\xe9"),
            body: Bytes::from_static(b"\x00\xff{}"),
            signed: Some(SignedHeaders {
                payload: "signed-payload".into(),
                nonce: "signed-nonce".into(),
                mac: "signed-mac".into(),
            }),
            bearer: None,
            ..managed_request()
        })
        .await;
    assert!(matches!(verdict, Ok(ManagedVerdict::Admitted)));
    let frames = rig.worker.frames();
    let params = &frames[0].1;
    assert_eq!(params["query_string"], "q=\u{e9}");
    assert_eq!(params["body"], "AP97fQ==");
    assert_eq!(
        sent_headers(params),
        json!([
            ["x-gobby-signed-payload", "signed-payload"],
            ["x-gobby-signed-nonce", "signed-nonce"],
            ["x-gobby-signed-mac", "signed-mac"],
            ["x-gobby-caller-project-id", "p-1"],
            ["x-gobby-session-id", "s-1"],
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn managed_binding_passes_the_workers_refusal_through() {
    let body = json!({"error": "Request rejected", "code": "signed_request_rejected"});
    let rig = rig([Answer::Reply(
        json!({"admitted": false, "status": 401, "body": body}),
    )]);
    let refused = WorkerManagedActivation::new(ops(&rig))
        .admit(managed_request())
        .await;
    let Ok(ManagedVerdict::Refused {
        status,
        body: answered,
    }) = refused
    else {
        panic!("the worker's refusal is a verdict: {refused:?}");
    };
    assert_eq!((status, answered), (StatusCode::UNAUTHORIZED, body));
}

#[tokio::test(start_paused = true)]
async fn managed_binding_maps_aborted_and_deadline_to_unavailable() {
    let unreadable = [
        json!({"aborted": true}),
        json!({"admitted": "true"}),
        json!({"admitted": true, "aborted": true}),
        json!({"admitted": false}),
        json!({"admitted": false, "status": 200, "body": {}}),
        json!({"admitted": false, "status": 302, "body": {}}),
        json!({"admitted": false, "status": 403, "body": "refused"}),
        json!(null),
    ];
    let count = unreadable.len();
    let errors = [
        Answer::Error("unknown_command", "unknown command"),
        Answer::Error("not_ready", "worker is not ready"),
        Answer::Error("op_failed", "raised"),
    ];
    let mut rig = rig([Answer::Reply(json!({"admitted": true}))]
        .into_iter()
        .chain(unreadable.into_iter().map(Answer::Reply))
        .chain(errors)
        .chain([Answer::Wedged]));
    let port = WorkerManagedActivation::new(ops(&rig));
    assert!(matches!(
        port.admit(managed_request()).await,
        Ok(ManagedVerdict::Admitted)
    ));
    for case in 0..count + 3 {
        let verdict = port.admit(managed_request()).await;
        assert_eq!(verdict.err(), Some(PortUnavailable), "case {case}");
    }
    let started = Instant::now();
    let late = port.admit(managed_request()).await;
    assert_eq!(late.err(), Some(PortUnavailable));
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(
        rig.worker.ops().len(),
        count + 5,
        "every call reached the worker"
    );
    // Managed admission runs before the caller is proven, so its missed wait retires nothing;
    // the exchange cuts the unanswered frame at its own bound and retires the worker then.
    assert!(
        rig.retires.try_recv().is_err(),
        "a missed wait alone replaces no worker"
    );
    assert!(
        rig.retires.recv().await.is_some(),
        "the exchange's cut does"
    );
    assert_eq!(started.elapsed(), UNADMITTED_BOUND);
    let none = WorkerManagedActivation::new(detached())
        .admit(managed_request())
        .await;
    assert_eq!(none.err(), Some(PortUnavailable));
}

/// The worker's HTTP listener: it records each request and answers by `respond`.
struct Http {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<(Method, String, HeaderMap)>>>,
}

impl Http {
    async fn answering(
        respond: impl Fn(&str) -> Response<Body> + Clone + Send + Sync + 'static,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let router = axum::Router::new().fallback(move |request: Request<Body>| {
            let uri = request.uri().to_string();
            let response = respond(&uri);
            record
                .lock()
                .unwrap()
                .push((request.method().clone(), uri, request.headers().clone()));
            async move { response }
        });
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { addr, seen }
    }

    /// One run in the answer.
    async fn with_a_run() -> Self {
        Self::answering(|_| ok(json!({"runs": [{"id": "run-1"}]}).to_string())).await
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Asserts each request was the read, and takes its headers without the host.
    fn take_headers(&self) -> Vec<HeaderMap> {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.into_iter()
            .map(|(method, uri, mut headers)| {
                assert_eq!((method, uri.as_str()), (Method::GET, RUNS_PATH));
                headers.remove(HOST);
                headers
            })
            .collect()
    }
}

fn ok(body: impl Into<Body>) -> Response<Body> {
    Response::new(body.into())
}

fn one_run() -> Result<Vec<Value>, PortUnavailable> {
    Ok(vec![json!({"id": "run-1"})])
}

fn pairs(pairs: &[(HeaderName, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(name.clone(), HeaderValue::from_str(value).unwrap());
    }
    headers
}

fn write_credential(home: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let path = break_glass::path(home);
    std::fs::write(&path, CREDENTIAL).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn protected_runs_binding_forwards_api_key_identity() {
    let worker = Http::with_a_run().await;
    let home = tempfile::tempdir().unwrap();
    write_credential(home.path());
    let port = WorkerProtectedRuns::new(worker.addr, home.path().to_owned());
    let identity = pairs(
        &authenticated_headers()
            .map(|name| (HeaderName::from_static(name), name))
            .collect::<Vec<_>>(),
    );
    let runs = port.protected_runs(&Caller::ApiKey(identity.clone())).await;
    assert_eq!(runs, one_run());
    assert_eq!(worker.take_headers(), [identity]);
}

#[tokio::test]
async fn protected_runs_binding_forwards_the_callers_cookie_or_break_glass() {
    let worker = Http::with_a_run().await;
    let home = tempfile::tempdir().unwrap();
    write_credential(home.path());
    let port = WorkerProtectedRuns::new(worker.addr, home.path().to_owned());
    let cookie = Caller::Cookie("class-a.token".into());
    assert_eq!(port.protected_runs(&cookie).await, one_run());
    let presented = Caller::BreakGlass("presented".into());
    assert_eq!(port.protected_runs(&presented).await, one_run());
    assert_eq!(
        worker.take_headers(),
        [
            pairs(&[(COOKIE, "gobby_session=class-a.token")]),
            pairs(&[(HeaderName::from_static(break_glass::HEADER), "presented")]),
        ]
    );
}

/// Reads as `caller` before and after gdaemon's own credential exists.
async fn reads_with_own_break_glass(caller: Caller) {
    let worker = Http::with_a_run().await;
    let home = tempfile::tempdir().unwrap();
    let port = WorkerProtectedRuns::new(worker.addr, home.path().to_owned());
    assert_eq!(port.protected_runs(&caller).await, Err(PortUnavailable));
    assert_eq!(worker.count(), 0, "no credential, no request");
    write_credential(home.path());
    assert_eq!(port.protected_runs(&caller).await, one_run());
    assert_eq!(
        worker.take_headers(),
        [pairs(&[(
            HeaderName::from_static(break_glass::HEADER),
            CREDENTIAL
        )])]
    );
}

#[tokio::test]
async fn signed_caller_reads_protected_runs_with_gdaemon_break_glass() {
    reads_with_own_break_glass(Caller::Signed).await;
}

#[tokio::test]
async fn managed_caller_reads_protected_runs_with_gdaemon_break_glass() {
    reads_with_own_break_glass(Caller::Managed).await;
}

#[tokio::test]
async fn protected_runs_binding_accepts_only_a_200_with_a_runs_array() {
    let answers = [
        (StatusCode::OK, r#"{"runs": []}"#),
        (StatusCode::OK, r#"{"runs": {}}"#),
        (StatusCode::OK, r#"{}"#),
        (StatusCode::OK, "not json"),
        (StatusCode::CREATED, r#"{"runs": []}"#),
        (StatusCode::UNAUTHORIZED, r#"{"runs": []}"#),
        (StatusCode::SERVICE_UNAVAILABLE, r#"{"runs": []}"#),
    ];
    let mut read = Vec::new();
    for (status, body) in answers {
        let worker = Http::answering(move |_| {
            let mut response = ok(body);
            *response.status_mut() = status;
            response
        })
        .await;
        let port = WorkerProtectedRuns::new(worker.addr, "/nonexistent".into());
        read.push(port.protected_runs(&Caller::Cookie("c".into())).await);
        assert_eq!(worker.count(), 1, "{status} {body}");
    }
    assert_eq!(read.remove(0), Ok(Vec::new()));
    assert_eq!(read, vec![Err(PortUnavailable); answers.len() - 1]);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let port = WorkerProtectedRuns::new(addr, "/nonexistent".into());
    let unreachable = port.protected_runs(&Caller::Cookie("c".into())).await;
    assert_eq!(unreachable, Err(PortUnavailable));
}

#[tokio::test]
async fn worker_client_never_follows_redirects() {
    let worker = Http::answering(|uri| {
        if uri != RUNS_PATH {
            return ok(r#"{"runs": []}"#);
        }
        let mut response = ok(r#"{"runs": []}"#);
        *response.status_mut() = StatusCode::FOUND;
        let target = HeaderValue::from_static("/elsewhere");
        response.headers_mut().insert(LOCATION, target);
        response
    })
    .await;
    let port = WorkerProtectedRuns::new(worker.addr, "/nonexistent".into());
    let runs = port.protected_runs(&Caller::Cookie("c".into())).await;
    assert_eq!(runs, Err(PortUnavailable));
    assert_eq!(worker.take_headers().len(), 1, "one request, to the read");
}

#[tokio::test(start_paused = true)]
async fn protected_runs_read_is_bounded_at_five_seconds() {
    // The listener's backlog takes the connection; nothing ever answers it.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = WorkerProtectedRuns::new(silent.local_addr().unwrap(), "/nonexistent".into());
    let started = Instant::now();
    let runs = port.protected_runs(&Caller::Cookie("c".into())).await;
    assert_eq!(runs, Err(PortUnavailable));
    assert_eq!(started.elapsed(), Duration::from_secs(5));
}

#[tokio::test]
async fn reply_over_limit_answers_typed_503() {
    const FAMILIES: &[&dyn RouteFamily<FrontDoorState>] = &[&AdminLifecycleFamily];
    let mut answered = Vec::new();
    for size in [MIB, MIB + 1] {
        let worker = Http::answering(move |_| {
            let mut body = br#"{"runs": []}"#.to_vec();
            body.resize(size, b' ');
            ok(body)
        })
        .await;
        let home = tempfile::tempdir().unwrap();
        let (stop, _requests) = StopControl::new();
        let mut ports = ports(Arc::new(Script::default()), stop);
        ports.protected_runs = Arc::new(WorkerProtectedRuns::new(
            worker.addr,
            home.path().to_owned(),
        ));
        let mut state = state(peer(), context(home.path(), RunnerMode::Rust, Some(ports)));
        state.admission = Some(worker_admission(AdmissionState::Open));
        let request = request(RESTART_PATH)
            .header(AUTHORIZATION, format!("Bearer {}", key()))
            .body(Body::empty())
            .unwrap();
        let door = native_door(state, FAMILIES);
        let response = door.handle(request, peer(), false).await;
        let retry = response.headers().get(RETRY_AFTER).cloned();
        let status = response.status();
        let body = to_bytes(response.into_body(), MIB).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        answered.push((status, retry, body["status"].clone()));
    }
    assert_eq!(answered[0].0, StatusCode::OK, "a reply at the limit");
    assert_eq!(
        answered[1],
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(HeaderValue::from_static("1")),
            json!("unavailable")
        )
    );
}

#[tokio::test(start_paused = true)]
async fn proof_binding_begins_then_polls() {
    for refusal in [json!(null), json!("the schema plan refused")] {
        let rig = rig([
            Answer::Reply(json!({"proof_id": "proof-1"})),
            Answer::Reply(json!({"done": false})),
            Answer::Reply(json!({"done": true, "refusal": refusal})),
        ]);
        let started = Instant::now();
        let answer = WorkerStartProof::new(ops(&rig)).refusal().await;
        assert_eq!(answer, Ok(refusal.as_str().map(str::to_owned)));
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        let poll = json!({"action": "poll", "proof_id": "proof-1"});
        let frame = |params: Value| ("restart_start_proof".to_owned(), params);
        assert_eq!(
            rig.worker.frames(),
            [
                frame(json!({"action": "begin", "proof_id": ""})),
                frame(poll.clone()),
                frame(poll),
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn proof_binding_maps_unknown_command_and_deadline() {
    const BEGUN: &str = r#"{"proof_id": "proof-1"}"#;
    const LATE: &str = "start proof did not finish within 60s";
    const MISSED: &str =
        "start proof call was written and missed its 1s wait; the worker is retired";
    const CLOSED: &str = "start proof is unavailable: the worker channel is closed or stopping";
    let begun = || Answer::Reply(serde_json::from_str(BEGUN).unwrap());
    let refuses = |text: &str| Ok(Some(text.to_owned()));
    let unknown = Answer::Error("unknown_command", "unknown command");
    let failed = Answer::Error("op_failed", "unknown proof_id");
    let cases = [
        (
            vec![unknown],
            refuses("start proof is unavailable: unknown_command"),
            0,
        ),
        (
            vec![begun(), failed.clone()],
            refuses("unknown proof_id"),
            250,
        ),
        (vec![failed], refuses("unknown proof_id"), 0),
        (vec![Answer::Wedged], refuses(MISSED), 1_000),
        (vec![begun(), Answer::Wedged], refuses(MISSED), 1_250),
        (
            std::iter::once(begun())
                .chain((0..300).map(|_| Answer::Reply(json!({"done": false}))))
                .collect(),
            refuses(LATE),
            62_000,
        ),
    ];
    for (case, (answers, expected, elapsed)) in cases.into_iter().enumerate() {
        let rig = rig(answers);
        let started = Instant::now();
        let answer = WorkerStartProof::new(ops(&rig)).refusal().await;
        assert_eq!(answer, expected, "case {case}");
        let elapsed = Duration::from_millis(elapsed);
        assert_eq!(started.elapsed(), elapsed, "case {case}");
    }
    let stopped = rig([]);
    stopped.stop.set();
    let answer = WorkerStartProof::new(ops(&stopped)).refusal().await;
    assert_eq!(answer, refuses(CLOSED), "a channel error");
}

/// Spawns a call that holds the exchange until the worker's gate opens, and waits until it is
/// written.
async fn hold_exchange(rig: &Rig) -> tokio::task::JoinHandle<Result<Value, OpError>> {
    let holder = rig.ops.clone();
    let far = Instant::now() + Duration::from_secs(100);
    let held = tokio::spawn(async move { holder.invoke("probe.held", json!({}), far).await });
    for _ in 0..1000 {
        if !rig.worker.ops().is_empty() {
            return held;
        }
        tokio::task::yield_now().await;
    }
    panic!("the holding call is written");
}

#[tokio::test(start_paused = true)]
async fn proof_binding_retries_a_call_still_queued_at_its_wait() {
    let mut rig = rig([
        Answer::Held(json!("held")),
        Answer::Reply(json!({"proof_id": "proof-1"})),
        Answer::Reply(json!({"done": true, "refusal": null})),
    ]);
    let held = hold_exchange(&rig).await;
    let worker = rig.worker.clone();
    let release = async move {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        worker.release();
    };
    let proof = WorkerStartProof::new(ops(&rig));
    let started = Instant::now();
    let (answer, ()) = tokio::join!(proof.refusal(), release);
    assert_eq!(answer, Ok(None), "a begin never written is begun again");
    assert_eq!(started.elapsed(), Duration::from_millis(1_750));
    assert_eq!(held.await.unwrap(), Ok(json!("held")));
    assert_eq!(
        rig.worker.ops(),
        ["probe.held", "restart_start_proof", "restart_start_proof"],
        "the abandoned begin wrote no frame"
    );
    assert!(rig.retires.try_recv().is_err(), "nothing was retired");
}

#[tokio::test(start_paused = true)]
async fn proof_binding_retries_a_full_queue() {
    use crate::lifecycle::worker_exchange::QUEUE_DEPTH;
    let queued = (0..QUEUE_DEPTH).map(|_| Answer::Reply(json!("queued")));
    let rig = rig(std::iter::once(Answer::Held(json!("held")))
        .chain(queued)
        .chain([
            Answer::Reply(json!({"proof_id": "proof-1"})),
            Answer::Reply(json!({"done": true, "refusal": null})),
        ]));
    let held = hold_exchange(&rig).await;
    let far = Instant::now() + Duration::from_secs(100);
    let fillers: Vec<_> = (0..QUEUE_DEPTH)
        .map(|_| {
            let filler = rig.ops.clone();
            tokio::spawn(async move { filler.invoke("probe.queued", json!({}), far).await })
        })
        .collect();
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let worker = rig.worker.clone();
    let release = async move {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        worker.release();
    };
    let proof = WorkerStartProof::new(ops(&rig));
    let (answer, ()) = tokio::join!(proof.refusal(), release);
    assert_eq!(
        answer,
        Ok(None),
        "a begin refused by a full queue is begun again"
    );
    assert_eq!(held.await.unwrap(), Ok(json!("held")));
    for filler in fillers {
        assert_eq!(filler.await.unwrap(), Ok(json!("queued")));
    }
    let ops = rig.worker.ops();
    assert_eq!(ops.len(), QUEUE_DEPTH + 3);
    assert_eq!(ops[QUEUE_DEPTH + 1..], ["restart_start_proof"; 2]);
}

#[tokio::test(start_paused = true)]
async fn proof_binding_is_unavailable_without_a_readable_answer() {
    let unreadable = [
        json!({"aborted": true}),
        json!({"done": true}),
        json!({"done": true, "refusal": 7}),
        json!({"done": "true", "refusal": null}),
        json!(null),
    ];
    for reply in unreadable {
        let rig = rig([
            Answer::Reply(json!({"proof_id": "proof-1"})),
            Answer::Reply(reply.clone()),
        ]);
        let answer = WorkerStartProof::new(ops(&rig)).refusal().await;
        assert_eq!(answer, Err(PortUnavailable), "{reply}");
        assert_eq!(rig.worker.ops().len(), 2, "{reply} answered the poll");
    }
    for reply in [json!({"aborted": true}), json!({"proof_id": 7}), json!({})] {
        let rig = rig([Answer::Reply(reply.clone())]);
        let answer = WorkerStartProof::new(ops(&rig)).refusal().await;
        assert_eq!(answer, Err(PortUnavailable), "{reply}");
        assert_eq!(rig.worker.ops().len(), 1, "{reply} answered the begin");
    }
    let answer = WorkerStartProof::new(detached()).refusal().await;
    assert_eq!(answer, Err(PortUnavailable));
}

#[tokio::test(start_paused = true)]
async fn notice_binding_bounds_at_five_seconds() {
    let seconds = Duration::from_secs;
    for (within, expected) in [(seconds(60), seconds(5)), (seconds(2), seconds(2))] {
        let rig = rig([Answer::Wedged]);
        let port = WorkerNotices::new(ops(&rig));
        let started = Instant::now();
        port.send(Notice::Back, started + within).await;
        assert_eq!(started.elapsed(), expected);
        assert_eq!(
            rig.worker.frames(),
            [(
                "restart_notice".to_owned(),
                json!({"notice": "back", "timeout_seconds": "5"})
            )]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn notice_binding_never_raises_and_never_sends_hold() {
    let rig = rig([
        Answer::Reply(json!({"aborted": true})),
        Answer::Error("op_failed", "raised"),
        Answer::Reply(json!({"sent": true})),
    ]);
    let port = WorkerNotices::new(ops(&rig));
    let deadline = Instant::now() + Duration::from_secs(60);
    for notice in [Notice::Back, Notice::Hold, Notice::Back, Notice::Back] {
        port.send(notice, deadline).await;
    }
    assert_eq!(rig.worker.ops(), ["restart_notice"; 3]);
    WorkerNotices::new(detached())
        .send(Notice::Back, deadline)
        .await;
}

/// One event: its level, target and every field (the message included) as text.
#[derive(Clone, Debug)]
struct LoggedEvent {
    level: tracing::Level,
    target: String,
    fields: Vec<(String, String)>,
}

impl LoggedEvent {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }
}

impl tracing::field::Visit for LoggedEvent {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.fields
            .push((field.name().to_owned(), value.to_owned()));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.fields
            .push((field.name().to_owned(), format!("{value:?}")));
    }
}

/// Every event logged while its guard is held, on this thread.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<LoggedEvent>>>);

impl Logged {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let logged = Self::default();
        let subscriber = tracing_subscriber::Registry::default().with(logged.clone());
        (logged, tracing::subscriber::set_default(subscriber))
    }

    fn warnings(&self) -> Vec<LoggedEvent> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|event| event.level == tracing::Level::WARN)
            .cloned()
            .collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logged {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut logged = LoggedEvent {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields: Vec::new(),
        };
        event.record(&mut logged);
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(logged);
    }
}

/// Each warning as (target, message, the named field, error).
fn causes<'a>(warnings: &'a [LoggedEvent], name: &str) -> Vec<[Option<&'a str>; 4]> {
    warnings
        .iter()
        .map(|event| {
            [
                Some(event.target.as_str()),
                event.field("message"),
                event.field(name),
                event.field("error"),
            ]
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn managed_admission_warns_why_it_is_unavailable_without_request_material() {
    let (logged, _guard) = Logged::capture();
    let rig = rig([
        Answer::Error("op_failed", "raised: worker-side text"),
        Answer::Error("not_ready", "worker is not ready"),
        Answer::Reply(json!({"aborted": true})),
        Answer::Reply(json!({"admitted": true})),
    ]);
    let port = WorkerManagedActivation::new(ops(&rig));
    for _ in 0..3 {
        let verdict = port.admit(managed_request()).await;
        assert_eq!(verdict.err(), Some(PortUnavailable));
    }
    assert!(matches!(
        port.admit(managed_request()).await,
        Ok(ManagedVerdict::Admitted)
    ));
    let none = WorkerManagedActivation::new(detached())
        .admit(managed_request())
        .await;
    assert_eq!(none.err(), Some(PortUnavailable));

    let warnings = logged.warnings();
    let unavailable = |error| {
        [
            Some("gobby.daemon"),
            Some("managed admission unavailable"),
            Some("admit_managed_activation"),
            Some(error),
        ]
    };
    assert_eq!(
        causes(&warnings, "op"),
        [
            unavailable("op_failed"),
            unavailable("not_serving"),
            unavailable("malformed_reply"),
            unavailable("not_serving"),
        ],
        "one warning per unavailable admission, naming the op and the error kind only"
    );
    let text = format!("{warnings:?}");
    for material in ["worker-side text", "aborted", BEARER, "Bearer"] {
        assert!(!text.contains(material), "the warning carries {material}");
    }
}

#[tokio::test(start_paused = true)]
async fn start_proof_warns_an_unreadable_reply_by_its_call() {
    let cases = [
        (vec![Answer::Reply(json!({"aborted": true}))], "begin"),
        (
            vec![
                Answer::Reply(json!({"proof_id": "proof-1"})),
                Answer::Reply(json!({"done": true})),
            ],
            "poll",
        ),
    ];
    for (answers, call) in cases {
        let (logged, _guard) = Logged::capture();
        let rig = rig(answers);
        let answer = WorkerStartProof::new(ops(&rig)).refusal().await;
        assert_eq!(answer, Err(PortUnavailable), "{call}");
        let warnings = logged.warnings();
        assert_eq!(
            causes(&warnings, "call"),
            [[
                Some("gobby.daemon"),
                Some("start proof reply unreadable"),
                Some(call),
                Some("malformed_reply"),
            ]],
            "{call}"
        );
        assert!(!format!("{warnings:?}").contains("proof-1"), "{call}");
    }
}
