//! `POST /api/runtime/signed-request/nonce` at the front door (rulings R16, R22, R24).
//!
//! The `runtime_signed` family issues the nonces only once it is activated Native. Until then
//! Python issues them, so the route is forwarded under every other mode. The expected bodies are
//! Python's own answers (`src/gobby/servers/routes/signed_request.py`), with two recorded
//! differences: a body that is not JSON answers one fixed 422, and a body over 2 MiB answers 413,
//! where Python has no bound.
//!
//! The store and its owner flag belong to the process, and nextest runs each test in its own.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{ActivationEntry, StartReport, activate_families};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::RUNTIME_SIGNED;
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::admission_runtime_public::{Seen, door, home, recording_backend, take_forwarded};

const NONCE_PATH: &str = "/api/runtime/signed-request/nonce";
const JSON_TYPE: Option<&str> = Some("application/json");

/// `e30` is urlsafe base64 of `{}`, the smallest capability payload.
const ACCEPTED: &[u8] = br#"{"payload":"e30"}"#;

/// How many unspent nonces Python's store holds.
const CAPACITY: usize = 256;

async fn activate(backend: RouteBackend) {
    let entries = [ActivationEntry::<FrontDoorState> {
        family: &RUNTIME_SIGNED,
        backend,
    }];
    let report = activate_families(
        &entries,
        &FamilyContext::unconfigured(),
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(report, Ok(StartReport::default()), "{backend:?} activates");
}

/// The client's answer: the status, and the body as JSON, or as a string when it is not JSON.
async fn send(door: &FrontDoor, content_type: Option<&str>, body: Vec<u8>) -> (u16, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(NONCE_PATH)
        .header("host", "127.0.0.1:60887");
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let request = request.body(Body::from(body)).expect("a request");
    let peer = "127.0.0.1:4100".parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// A door over the activated native family, and its recording backend.
async fn native_door(home: &tempfile::TempDir) -> (FrontDoor, Seen) {
    let (target, seen) = recording_backend().await;
    activate(RouteBackend::Native).await;
    let door = door(target, home, &RUNTIME_SIGNED, RouteBackend::Native);
    (door, seen)
}

/// Whether an answer is a 200 that carries a nonce and nothing else.
fn is_nonce((status, body): &(u16, Value)) -> bool {
    *status == 200
        && body.as_object().is_some_and(|members| members.len() == 1)
        && body["nonce"]
            .as_str()
            .is_some_and(|nonce| !nonce.is_empty())
}

/// A refused request: the case, the content type, the body and the expected answer.
type Refusal = (&'static str, Option<&'static str>, Vec<u8>, (u16, Value));

/// FastAPI's 422 for one validation error.
fn invalid(error: Value) -> (u16, Value) {
    (422, json!({"detail": [error]}))
}

fn not_an_object(input: Value) -> (u16, Value) {
    invalid(json!({
        "type": "model_attributes_type",
        "loc": ["body"],
        "msg": "Input should be a valid dictionary or object to extract fields from",
        "input": input,
    }))
}

fn not_a_string(input: Value) -> (u16, Value) {
    invalid(json!({
        "type": "string_type",
        "loc": ["body", "payload"],
        "msg": "Input should be a valid string",
        "input": input,
    }))
}

#[tokio::test]
async fn nonce_route_400_422_503_bodies() {
    let home = home();
    let (door, seen) = native_door(&home).await;
    let no_body = || {
        invalid(json!({
            "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
        }))
    };
    let not_a_capability = || (400, json!({"error": "invalid capability payload"}));
    let of_length = |length: usize| json!({"payload": "A".repeat(length)}).to_string();
    let text = String::from_utf8_lossy(ACCEPTED).into_owned();

    let refusals: Vec<Refusal> = vec![
        ("an empty body", JSON_TYPE, Vec::new(), no_body()),
        ("null", JSON_TYPE, b"null".to_vec(), no_body()),
        (
            "no content type",
            None,
            ACCEPTED.to_vec(),
            not_an_object(json!(text)),
        ),
        (
            "a text content type",
            Some("text/plain"),
            ACCEPTED.to_vec(),
            not_an_object(json!(text)),
        ),
        (
            "an array",
            JSON_TYPE,
            b"[1]".to_vec(),
            not_an_object(json!([1])),
        ),
        (
            "a string",
            JSON_TYPE,
            br#""x""#.to_vec(),
            not_an_object(json!("x")),
        ),
        (
            "no payload",
            JSON_TYPE,
            br#"{"other":1}"#.to_vec(),
            invalid(json!({
                "type": "missing",
                "loc": ["body", "payload"],
                "msg": "Field required",
                "input": {"other": 1},
            })),
        ),
        (
            "a null payload",
            JSON_TYPE,
            br#"{"payload":null}"#.to_vec(),
            not_a_string(Value::Null),
        ),
        (
            "a number payload",
            JSON_TYPE,
            br#"{"payload":3}"#.to_vec(),
            not_a_string(json!(3)),
        ),
        (
            "an empty payload",
            JSON_TYPE,
            br#"{"payload":""}"#.to_vec(),
            invalid(json!({
                "type": "string_too_short",
                "loc": ["body", "payload"],
                "msg": "String should have at least 1 character",
                "input": "",
                "ctx": {"min_length": 1},
            })),
        ),
        (
            "4097 characters",
            JSON_TYPE,
            of_length(4097).into_bytes(),
            invalid(json!({
                "type": "string_too_long",
                "loc": ["body", "payload"],
                "msg": "String should have at most 4096 characters",
                "input": "A".repeat(4097),
                "ctx": {"max_length": 4096},
            })),
        ),
        (
            "4096 characters",
            JSON_TYPE,
            of_length(4096).into_bytes(),
            not_a_capability(),
        ),
        (
            "a non-ASCII payload",
            JSON_TYPE,
            r#"{"payload":"é"}"#.as_bytes().to_vec(),
            not_a_capability(),
        ),
        (
            "a payload that holds a list",
            JSON_TYPE,
            br#"{"payload":"W10"}"#.to_vec(),
            not_a_capability(),
        ),
        (
            "invalid UTF-8",
            JSON_TYPE,
            b"{\"payload\":\"\xff\"}".to_vec(),
            (
                400,
                json!({"detail": "There was an error parsing the body"}),
            ),
        ),
        (
            "malformed JSON, where Python also says where its decoder stopped",
            JSON_TYPE,
            b"{".to_vec(),
            (422, json!({"detail": "invalid nonce request"})),
        ),
    ];
    for (case, content_type, body, expected) in refusals {
        assert_eq!(send(&door, content_type, body).await, expected, "{case}");
    }

    let accepted: [(&str, Option<&str>, &[u8]); 4] = [
        ("an object payload", JSON_TYPE, ACCEPTED),
        (
            "a vendor JSON type",
            Some("application/x+json; charset=utf-8"),
            ACCEPTED,
        ),
        (
            "another member",
            JSON_TYPE,
            br#"{"payload":"e30","other":1}"#,
        ),
        (
            "characters outside the alphabet",
            JSON_TYPE,
            br#"{"payload":"e 3 0"}"#,
        ),
    ];
    for (case, content_type, body) in accepted {
        let answer = send(&door, content_type, body.to_vec()).await;
        assert!(is_nonce(&answer), "{case}: {answer:?}");
    }

    // No refusal above took a place in the store.
    for issued in accepted.len()..CAPACITY {
        let answer = send(&door, JSON_TYPE, ACCEPTED.to_vec()).await;
        assert!(is_nonce(&answer), "nonce {}: {answer:?}", issued + 1);
    }
    assert_eq!(
        send(&door, JSON_TYPE, ACCEPTED.to_vec()).await,
        (503, json!({"error": "signed request nonces are exhausted"})),
        "the store is full"
    );
    assert_eq!(take_forwarded(&seen), vec![], "nothing reaches Python");
}

/// axum's default body limit, 2 MiB, is the route's stated bound (R22.4).
#[tokio::test]
async fn nonce_body_over_2mib_413() {
    const LIMIT: usize = 2 * 1024 * 1024;
    let home = home();
    let (door, seen) = native_door(&home).await;
    // JSON allows the trailing spaces, so only the length differs between the two.
    let padded = |length: usize| {
        let mut body = ACCEPTED.to_vec();
        body.resize(length, b' ');
        body
    };
    let at_limit = send(&door, JSON_TYPE, padded(LIMIT)).await;
    assert!(is_nonce(&at_limit), "at the limit: {at_limit:?}");
    let (status, _) = send(&door, JSON_TYPE, padded(LIMIT + 1)).await;
    assert_eq!(status, 413, "one byte over the limit");
    assert_eq!(take_forwarded(&seen), vec![], "nothing reaches Python");
}

#[tokio::test]
async fn nonce_route_proxied_while_dormant() {
    let (target, seen) = recording_backend().await;
    let home = home();
    let python = (200, json!("backend"));
    let once = vec![(NONCE_PATH.to_owned(), ACCEPTED.to_vec())];
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        activate(backend).await;
        let door = door(target, &home, &RUNTIME_SIGNED, backend);
        assert_eq!(
            (
                send(&door, JSON_TYPE, ACCEPTED.to_vec()).await,
                take_forwarded(&seen)
            ),
            (python.clone(), once.clone()),
            "{backend:?}: Python answers the one forward"
        );
    }

    // Routed Native but not activated, the family does not own the store, so Python still answers.
    let door = door(target, &home, &RUNTIME_SIGNED, RouteBackend::Native);
    assert_eq!(
        (
            send(&door, JSON_TYPE, ACCEPTED.to_vec()).await,
            take_forwarded(&seen)
        ),
        (python, once),
        "Native before activation"
    );

    activate(RouteBackend::Native).await;
    let answer = send(&door, JSON_TYPE, ACCEPTED.to_vec()).await;
    assert!(is_nonce(&answer), "activated: {answer:?}");
    assert_eq!(take_forwarded(&seen), vec![], "activated: issued here");
}
