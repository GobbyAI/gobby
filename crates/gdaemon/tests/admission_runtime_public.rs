//! Ownership of the runtime family's public paths at the front door (rulings R19, R29).
//!
//! `POST /api/runtime/handshake/challenge` is split: the challenge surface answers the
//! interactive kind and unknown kinds under every route mode, and hands a managed challenge
//! on. The runtime family then answers that managed challenge natively when it is routed
//! Native, and the request is forwarded to Python when it is routed Proxy.
//! `POST /api/runtime/signed-request/nonce` is never the runtime family's: it is forwarded
//! under both modes while the signed family stays on Proxy (R16, R19).
//!
//! The managed proof oracle is Python's (`src/gobby/runtime_grants/handshake.py:70-103`,
//! `src/gobby/servers/routes/runtime_handshake.py:146-178`): for a Python-minted agent token
//! from `agent_token_vectors.json`, the proof over the token's claims is HMAC-SHA256 keyed by
//! the token's signature over the nonce (`tests/servers/routes/test_runtime_handshake.py:62-85`,
//! :217-249). A live stub backend records every forward, so "proxied" is observed. The public
//! paths read no database: the runtime family's pool points at a closed port.
//!
//! Compare forwards a managed challenge or a handshake once, answers the client with Python's
//! reply, and logs what the runtime family's check made of it (R29). The stub answers what the
//! test scripts. The handshake tests run on a seeded run database, where the native door's own
//! grant stands in for Python's: both sign the same payload with the same secret.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use bytes::Bytes;
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::grant::GrantBundle;
use gobby_core::grant::presentation::sign_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record, log_path};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::RuntimeFamily;
use gobby_test_support::credentials::write_capability_signing_key;
use hmac::{Hmac, Mac};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio_postgres::Client;

use super::a1_native_replay::{
    HANDSHAKE_PATH, RunContext, bearer, exchange, hub_door, in_fresh_run, run_pool, tool_handshake,
};

const CHALLENGE_PATH: &str = "/api/runtime/handshake/challenge";
const NONCE_PATH: &str = "/api/runtime/signed-request/nonce";
const HOST: &str = "127.0.0.1:60887";
const PEER: &str = "127.0.0.1:4100";
const BACKEND: &str = "backend";
const INTERACTIVE_API_KEY: &str = "runtime-public-interactive-key";

/// The Python-minted agent token vectors (generator and command in the file's `generated_by`).
const AGENT_TOKEN_VECTORS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gcore/tests/fixtures/agent_token_vectors.json"
));

/// A Python-minted agent_run token.
const MANAGED_CASE: &str = "minted_agent_run_token_timed_verifies";

/// The nonce REC-PILOT recorded for the managed challenge (a1_runtime_challenge_managed_ok).
const NONCE: &str = "c3ludGhldGljLW5vbmNl";

fn vectors() -> Value {
    serde_json::from_str(AGENT_TOKEN_VECTORS).expect("the agent token vectors parse")
}

pub(super) fn signing_key() -> [u8; 32] {
    let document = vectors();
    let hex = document["signing_key_hex"]
        .as_str()
        .expect("the vectors name their signing key");
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("a hex byte"))
        .collect();
    bytes
        .try_into()
        .expect("the vector signing key is 32 bytes")
}

/// Python's `urlsafe_b64decode(text + "=" * (-len(text) % 4))`.
fn urlsafe(text: &str) -> Vec<u8> {
    URL_SAFE
        .decode(text)
        .or_else(|_| URL_SAFE_NO_PAD.decode(text))
        .expect("a urlsafe base64 segment")
}

/// The managed token's claims and the proof Python answers for them over [`NONCE`].
fn managed_vector() -> (Value, String) {
    let document = vectors();
    let case = document["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|case| case["name"] == MANAGED_CASE)
        .expect("the managed token vector");
    assert_eq!(case["key"], "signing", "the vector is signed with its key");
    let token = case["token"].as_str().expect("the vector token");
    let segments: Vec<&str> = token.split('.').collect();
    assert_eq!(segments.len(), 3, "a three-part token");
    let claims: Value = serde_json::from_slice(&urlsafe(segments[1])).expect("token claims");
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&urlsafe(segments[2])).expect("an HMAC key of any length");
    mac.update(&urlsafe(NONCE));
    let proof = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    (claims, proof)
}

/// What the backend saw: each forwarded path and body.
pub(super) type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// What the backend answers next: the status and the body.
type Script = Arc<Mutex<(u16, Vec<u8>)>>;

pub(super) async fn recording_backend() -> (SocketAddr, Seen) {
    let script = Arc::new(Mutex::new((200, BACKEND.as_bytes().to_vec())));
    scripted_backend(script).await
}

async fn scripted_backend(script: Script) -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            let script = Arc::clone(&script);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    let script = Arc::clone(&script);
                    async move {
                        let path = request.uri().path().to_owned();
                        let body = request
                            .into_body()
                            .collect()
                            .await
                            .map(|collected| collected.to_bytes().to_vec())
                            .unwrap_or_default();
                        record.lock().expect("backend record").push((path, body));
                        let (status, body) = script.lock().expect("backend script").clone();
                        let mut response = Response::new(Full::new(Bytes::from(body)));
                        *response.status_mut() =
                            StatusCode::from_u16(status).expect("a scripted status");
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

pub(super) fn take_forwarded(seen: &Seen) -> Vec<(String, Vec<u8>)> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// A pool whose every connection attempt fails: the public paths read no database.
fn unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-runtime-public-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

/// A Gobby home with the machine identity, a bootstrap carrying the API key the interactive
/// surface derives its proof key from, and the vector's capability signing key.
pub(super) fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temporary gobby home");
    std::fs::write(
        home.path().join("machine_id"),
        "21000000-0000-4000-8000-000000000002",
    )
    .expect("machine id");
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        format!(
            "database_url: 'postgresql://test@127.0.0.1:1/test'\napi_key: {INTERACTIVE_API_KEY}\n"
        ),
    )
    .expect("bootstrap");
    write_capability_signing_key(home.path(), &signing_key()).expect("signing key");
    home
}

fn runtime(home: &tempfile::TempDir) -> &'static RuntimeFamily {
    Box::leak(Box::new(RuntimeFamily::new(
        unreachable_pool(),
        home.path().to_owned(),
    )))
}

/// The production door over `family` routed `backend`, plus the native surfaces. A Compare door
/// logs under `home`.
pub(super) fn door(
    target: SocketAddr,
    home: &tempfile::TempDir,
    family: &'static dyn RouteFamily<FrontDoorState>,
    backend: RouteBackend,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new(
            "runtime-public-boot-secret".into(),
            None,
            home.path().join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let mut state = FrontDoorState::new(target, BackendState::Down, auth)
        .with_credential_home(home.path().to_path_buf());
    if backend == RouteBackend::Compare {
        state.compare_log = Some(Arc::new(
            CompareLog::open(home.path()).expect("compare log"),
        ));
    }
    let routes = BTreeMap::from([(family.name().to_owned(), backend)]);
    let table = RouteTable::new(&[family], &routes, &state);
    FrontDoor::new(state, table)
}

/// One client answer: status, Cache-Control and the body (a non-JSON body reads as a string).
type Answer = (u16, Option<String>, Value);

async fn post(door: &FrontDoor, path: &str, body: &Value) -> Answer {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .body(Body::from(body.to_string()))
        .expect("a request");
    request
        .headers_mut()
        .insert("host", HeaderValue::from_static(HOST));
    request
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let cache = response
        .headers()
        .get("cache-control")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, cache, body)
}

/// The backend's own answer, as the client sees a forwarded request.
fn forwarded() -> Answer {
    (200, None, Value::String(BACKEND.into()))
}

fn parts(method: Method, path: &str, admission: Admission) -> Parts {
    let (mut parts, ()) = Request::builder()
        .method(method)
        .uri(path)
        .body(())
        .expect("request parts")
        .into_parts();
    parts.extensions.insert(admission);
    parts
}

#[tokio::test]
async fn managed_challenge_native_under_native_proxied_under_proxy() {
    let (target, seen) = recording_backend().await;
    let home = home();
    let runtime = runtime(&home);
    let (claims, proof) = managed_vector();
    let managed = json!({"nonce": NONCE, "kind": "managed", "claims": claims});
    let interactive = json!({"nonce": NONCE, "kind": "interactive"});
    let unknown = json!({"nonce": NONCE, "kind": "other"});

    // The surface answers the interactive and unknown kinds under every mode; neither is
    // forwarded nor reaches the family.
    for backend in [RouteBackend::Proxy, RouteBackend::Native] {
        let door = door(target, &home, runtime, backend);
        let (status, cache, body) = post(&door, CHALLENGE_PATH, &interactive).await;
        assert_eq!(
            (status, cache.as_deref(), take_forwarded(&seen)),
            (200, Some("no-store"), vec![]),
            "{backend:?}: the surface answers an interactive challenge"
        );
        assert!(
            body["proof"]
                .as_str()
                .is_some_and(|proof| proof.len() == 64),
            "{backend:?}: an interactive proof is 64 hex characters"
        );
        assert_eq!(
            (
                post(&door, CHALLENGE_PATH, &unknown).await,
                take_forwarded(&seen)
            ),
            (
                (
                    403,
                    None,
                    json!({
                        "code": "claims_mismatch",
                        "error": "claims_mismatch",
                        "message": "unknown challenge kind other",
                    })
                ),
                vec![]
            ),
            "{backend:?}: the surface refuses an unknown kind (handshake.py:76-77)"
        );
    }

    // Proxy: the managed challenge is forwarded once, body unchanged.
    let proxied = door(target, &home, runtime, RouteBackend::Proxy);
    assert_eq!(
        (
            post(&proxied, CHALLENGE_PATH, &managed).await,
            take_forwarded(&seen)
        ),
        (
            forwarded(),
            vec![(CHALLENGE_PATH.to_owned(), managed.to_string().into_bytes())]
        ),
        "Proxy: the managed challenge reaches Python unchanged"
    );

    // Native: the runtime family answers Python's proof itself and nothing is forwarded.
    let native = door(target, &home, runtime, RouteBackend::Native);
    let answer = post(&native, CHALLENGE_PATH, &managed).await;
    let reached = take_forwarded(&seen);
    assert_eq!(
        (answer, reached.len()),
        (
            (200, Some("no-store".to_owned()), json!({"proof": proof})),
            0
        ),
        "Native: the runtime family answers the managed challenge without forwarding it"
    );
}

#[tokio::test]
async fn nonce_path_never_claimed_by_runtime() {
    let (target, seen) = recording_backend().await;
    let home = home();
    let runtime = runtime(&home);
    // `e30` is urlsafe base64 of `{}`, a capability payload Python's route accepts
    // (signed_request.py:27-34).
    let body = json!({"payload": "e30"});
    for backend in [RouteBackend::Proxy, RouteBackend::Native] {
        let door = door(target, &home, runtime, backend);
        assert_eq!(
            (post(&door, NONCE_PATH, &body).await, take_forwarded(&seen)),
            (
                forwarded(),
                vec![(NONCE_PATH.to_owned(), body.to_string().into_bytes())]
            ),
            "{backend:?}: the nonce request is forwarded unchanged"
        );
    }
    for admission in [
        Admission::Unauthenticated,
        Admission::Admitted(Caller::ApiKey {
            user_id: "user-1".into(),
            machine_id: "machine-1".into(),
            key_id: "api-key".into(),
        }),
    ] {
        let parts = parts(Method::POST, NONCE_PATH, admission.clone());
        assert!(
            !<RuntimeFamily as RouteFamily<FrontDoorState>>::claims(runtime, &parts),
            "the runtime family does not claim the nonce path for {admission:?}"
        );
    }
}

/// One logged Compare outcome: the path, the outcome and the reason.
type Logged = (String, Outcome, Option<String>);

fn logged(home: &Path) -> Vec<Logged> {
    std::fs::read_to_string(log_path(home))
        .expect("the compare log")
        .lines()
        .map(|line| {
            let record: Record = serde_json::from_str(line).expect("a compare record");
            (record.path, record.outcome, record.detail)
        })
        .collect()
}

fn verified(path: &str) -> Logged {
    (path.to_owned(), Outcome::Verified, None)
}

fn skipped(path: &str) -> Logged {
    (path.to_owned(), Outcome::Skipped, None)
}

fn mismatched(path: &str, reason: &str) -> Logged {
    (path.to_owned(), Outcome::Mismatch, Some(reason.to_owned()))
}

/// Every file under `home` but the logs, with its bytes.
fn files(home: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut directories = vec![home.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).expect("a home directory") {
            let path = entry.expect("a home entry").path();
            if path == home.join("logs") {
                continue;
            }
            if path.is_dir() {
                directories.push(path);
            } else {
                let name = path.strip_prefix(home).expect("a path under the home");
                let bytes = std::fs::read(&path).expect("a home file");
                found.insert(name.display().to_string(), bytes);
            }
        }
    }
    found
}

/// The rows a handshake writes: the principal bindings and the expiry notices.
async fn rows(db: &Client) -> Result<String, String> {
    let row = db
        .query_one(
            "SELECT jsonb_build_object( \
                 'bindings', (SELECT jsonb_agg(to_jsonb(b) ORDER BY b.role_name) \
                              FROM gobby_agent_auth.principal_bindings b), \
                 'notices', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.id) \
                             FROM inter_session_messages m))::text",
            &[],
        )
        .await
        .map_err(|error| format!("read the handshake's rows: {error}"))?;
    Ok(row.get(0))
}

/// A refusal as Python's handshake route answers it.
fn refused(code: &str) -> (u16, Value) {
    (403, json!({"code": code, "error": code, "message": code}))
}

#[tokio::test]
async fn managed_challenge_compare_verifies_one_proxy_write() {
    let script: Script = Arc::default();
    let (target, seen) = scripted_backend(Arc::clone(&script)).await;
    let home = home();
    let runtime = runtime(&home);
    let door = door(target, &home, runtime, RouteBackend::Compare);
    let (claims, proof) = managed_vector();
    let managed = json!({"nonce": NONCE, "kind": "managed", "claims": claims});
    let before = files(home.path());

    for answer in [json!({"proof": proof}), json!({"proof": "0".repeat(64)})] {
        *script.lock().expect("backend script") = (200, answer.to_string().into_bytes());
        assert_eq!(
            (
                post(&door, CHALLENGE_PATH, &managed).await,
                take_forwarded(&seen)
            ),
            (
                (200, None, answer),
                vec![(CHALLENGE_PATH.to_owned(), managed.to_string().into_bytes())]
            ),
            "Compare: one unchanged forward, and the client gets Python's answer"
        );
    }
    assert_eq!(
        logged(home.path()),
        [
            verified(CHALLENGE_PATH),
            mismatched(CHALLENGE_PATH, "/proof")
        ],
        "the runtime family checks Python's proof against its own"
    );
    assert_eq!(files(home.path()), before, "the check writes no file");
}

/// What a Compare run left: the logged outcomes, the answers the client got with the forwards
/// each caused, and whether the handshake's rows and files are as they were.
struct Compared {
    logged: Vec<Logged>,
    exchanges: Vec<Exchanged>,
    unchanged: bool,
}

/// One exchange: whether the client got the scripted answer, and the forwarded paths and bodies.
type Exchanged = (bool, Vec<(String, Vec<u8>)>);

/// Sends `spec` through a Compare door once for each scripted answer.
async fn compared(
    run: &RunContext<'_>,
    spec: &Value,
    headers: &[(String, String)],
    answers: &[(u16, Value)],
) -> Result<Compared, String> {
    let script: Script = Arc::default();
    let (target, seen) = scripted_backend(Arc::clone(&script)).await;
    let pool = run_pool(run.run_url);
    let door = hub_door(&pool, run.home, &[], target, RouteBackend::Compare);
    let before = (rows(run.db).await?, files(run.home));
    let mut exchanges = Vec::new();
    for (status, body) in answers {
        let body = body.to_string().into_bytes();
        *script.lock().expect("backend script") = (*status, body.clone());
        let answer = exchange(&door, spec, headers).await;
        exchanges.push((
            answer.status == *status && answer.body == body,
            take_forwarded(&seen),
        ));
    }
    Ok(Compared {
        logged: logged(run.home),
        exchanges,
        unchanged: (rows(run.db).await?, files(run.home)) == before,
    })
}

/// Each exchange forwarded `spec` once, unchanged, and answered the client with Python's reply.
fn assert_one_forward_each(compared: &Compared, spec: &Value) {
    let forward = (
        HANDSHAKE_PATH.to_owned(),
        serde_json::to_vec(&spec["body"]).expect("a body"),
    );
    for (at, exchange) in compared.exchanges.iter().enumerate() {
        assert_eq!(
            exchange,
            &(true, vec![forward.clone()]),
            "answer {at}: one unchanged forward, and the client gets Python's answer"
        );
    }
    assert!(
        compared.unchanged,
        "the check changes no binding, notice or file"
    );
}

/// A 200 from the native door, in Python's place.
async fn granted(
    run: &RunContext<'_>,
    spec: &Value,
    headers: &[(String, String)],
) -> Result<Value, String> {
    let answer = exchange(run.door, spec, headers).await;
    if answer.status != 200 {
        return Err(format!("the native handshake answered {}", answer.status));
    }
    Ok(answer.json())
}

#[test]
fn managed_handshake_compare_rejects_wrong_refusal_or_generation() {
    let (spec, compared) = in_fresh_run(None, async |run| {
        let (spec, headers) = tool_handshake(run, "a1_runtime_compare_managed").await?;
        let response = granted(run, &spec, &headers).await?;

        // The next generation, signed as the deployment signs.
        let mut next = response.clone();
        let generation = &mut next["grant"]["capabilities"]["postgres"]["credential_generation"];
        *generation = json!(
            generation
                .as_i64()
                .ok_or("the grant names its credential generation")?
                + 1
        );
        let grant: GrantBundle =
            serde_json::from_value(next["grant"].clone()).map_err(|error| error.to_string())?;
        let secret: String = run
            .db
            .query_one(
                "SELECT grant_signing_secret FROM deployment_runtime WHERE deployment_token = $1",
                &[&grant.deployment.token],
            )
            .await
            .map_err(|error| format!("the grant signing secret: {error}"))?
            .get(0);
        let grant = sign_grant(&grant, secret.as_bytes()).map_err(|error| error.to_string())?;
        next["grant"] = serde_json::to_value(grant).map_err(|error| error.to_string())?;

        let answers = [
            (200, response),
            (200, next),
            refused("claims_mismatch"),
            refused("credential_issuance_failed"),
        ];
        let compared = compared(run, &spec, &headers, &answers).await?;
        Ok((spec, compared))
    });
    assert_one_forward_each(&compared, &spec);
    assert_eq!(
        compared.logged,
        [
            verified(HANDSHAKE_PATH),
            mismatched(
                HANDSHAKE_PATH,
                "/grant/capabilities/postgres/credential_generation"
            ),
            mismatched(HANDSHAKE_PATH, "/code"),
            verified(HANDSHAKE_PATH),
        ],
        "a managed grant names the execution's current generation, and claims that pass the pure \
         checks are refused only as credential_issuance_failed"
    );
}

/// The interactive half is as before: the surface answers the challenge with no forward and no
/// record, an operator's grant is verified, and an operator's refusal is skipped.
#[test]
fn interactive_compare_unchanged() {
    let (spec, compared, challenge) = in_fresh_run(None, async |run| {
        let (spec, _) = tool_handshake(run, "a1_runtime_compare_interactive").await?;
        let headers = vec![bearer(run.operator)];
        let response = granted(run, &spec, &headers).await?;
        let answers = [(200, response), refused("claims_mismatch")];
        let compared = compared(run, &spec, &headers, &answers).await?;

        let (target, seen) = recording_backend().await;
        let pool = run_pool(run.run_url);
        let door = hub_door(&pool, run.home, &[], target, RouteBackend::Compare);
        let interactive = json!({"nonce": NONCE, "kind": "interactive"});
        let (status, _, body) = post(&door, CHALLENGE_PATH, &interactive).await;
        let challenge = (
            status,
            body["proof"].as_str().map(str::len),
            take_forwarded(&seen).len(),
            logged(run.home).len(),
        );
        Ok((spec, compared, challenge))
    });
    assert_one_forward_each(&compared, &spec);
    assert_eq!(
        compared.logged,
        [verified(HANDSHAKE_PATH), skipped(HANDSHAKE_PATH)]
    );
    assert_eq!(
        challenge,
        (200, Some(64), 0, compared.logged.len()),
        "the surface answers an interactive challenge with no forward and no record"
    );
}
