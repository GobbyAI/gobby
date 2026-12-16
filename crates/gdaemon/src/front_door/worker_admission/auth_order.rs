//! Front-door authentication answers before the admission gate on every hook POST.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, Response, StatusCode};
use gobby_core::api_key_format;
use gobby_core::recovery_step::RecoverySlot;
use serde_json::Value;

use super::super::{FrontDoor, auth, routes::RouteTable};
use super::{Worker, unavailable};

const HOOK_PATH: &str = "/api/hooks/execute";

/// Resolves one synthetic key hash and counts every lookup.
struct CountingResolver {
    known_hash: String,
    calls: AtomicUsize,
}

impl CountingResolver {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl auth::KeyResolver for CountingResolver {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> auth::ResolveFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let known = key_hash == self.known_hash;
        Box::pin(async move {
            Ok(known.then(|| auth::KeyIdentity {
                user_id: "synthetic-user".into(),
                machine_id: "synthetic-machine".into(),
                key_id: "synthetic-key".into(),
            }))
        })
    }
}

fn known_key() -> String {
    api_key_format::encode(&[7; 32])
}

fn unknown_key() -> String {
    api_key_format::encode(&[9; 32])
}

/// What front-door authentication does with a credential shape.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Door {
    /// 401 `missing_auth` from the front door itself.
    Refuses,
    /// The request reaches the worker leg.
    Passes,
}

struct Shape {
    name: &'static str,
    headers: Vec<(&'static str, HeaderValue)>,
    door: Door,
    key_lookups: usize,
}

fn shape(name: &'static str, headers: Vec<(&'static str, HeaderValue)>, door: Door) -> Shape {
    Shape {
        name,
        headers,
        door,
        key_lookups: 0,
    }
}

fn value(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).unwrap()
}

/// The credential shapes of the hook-auth case list, as headers on a hook POST.
fn shapes() -> Vec<Shape> {
    let agent = |session: &str, run: &str| {
        vec![
            (
                "authorization",
                value("Bearer gobby-agent-v1.e30.c3ludGhldGlj"),
            ),
            ("x-gobby-caller-project-id", value("synthetic-project")),
            ("x-gobby-session-id", value(session)),
            ("x-gobby-agent-run-id", value(run)),
        ]
    };
    vec![
        shape("no credential", vec![], Door::Passes),
        shape(
            "break-glass",
            vec![("x-gobby-break-glass", value("synthetic-break-glass"))],
            Door::Passes,
        ),
        Shape {
            key_lookups: 1,
            ..shape(
                "resolved api key",
                vec![("authorization", value(&format!("Bearer {}", known_key())))],
                Door::Passes,
            )
        },
        shape(
            "client-forged front-door identity",
            vec![
                ("x-gobby-front-door", value("test-secret")),
                ("x-gobby-user-id", value("synthetic-user")),
                ("x-gobby-machine-id", value("synthetic-machine")),
                ("x-gobby-key-id", value("synthetic-key")),
            ],
            Door::Passes,
        ),
        shape(
            "agent bearer with matching identity",
            agent("synthetic-session", "synthetic-run"),
            Door::Passes,
        ),
        shape(
            "agent bearer naming another session",
            agent("synthetic-other-session", "synthetic-run"),
            Door::Passes,
        ),
        shape(
            "agent bearer with an inactive run",
            agent("synthetic-session", "synthetic-inactive-run"),
            Door::Passes,
        ),
        shape(
            "bearer with no identity headers",
            vec![(
                "authorization",
                value("Bearer gobby-agent-v1.e30.c3ludGhldGlj"),
            )],
            Door::Passes,
        ),
        shape(
            "session cookie",
            vec![("cookie", value("gobby_session=synthetic-session-token"))],
            Door::Passes,
        ),
        shape(
            "bad session cookie",
            vec![("cookie", value("gobby_session=synthetic-wrong-token"))],
            Door::Passes,
        ),
        shape(
            "browser cookie",
            vec![(
                "cookie",
                value("gobby_session=browser-testing.c3ludGhldGlj.00"),
            )],
            Door::Passes,
        ),
        shape(
            "break-glass with a session selector",
            vec![
                ("x-gobby-break-glass", value("synthetic-break-glass")),
                ("x-gobby-session-id", value("synthetic-session")),
            ],
            Door::Passes,
        ),
        shape(
            "non-bearer scheme",
            vec![("authorization", value("Basic c3ludGhldGlj"))],
            Door::Passes,
        ),
        // A bearer the front door cannot resolve as an API key is Python's to answer, so it
        // meets the gate like any other credential the door passes.
        shape(
            "bare bearer",
            vec![("authorization", value("Bearer"))],
            Door::Passes,
        ),
        shape(
            "unparseable bearer",
            vec![("authorization", value("Bearer synthetic-not-a-key"))],
            Door::Passes,
        ),
        shape(
            "non-utf8 authorization",
            vec![(
                "authorization",
                HeaderValue::from_bytes(b"Bearer \xff").unwrap(),
            )],
            Door::Passes,
        ),
        Shape {
            key_lookups: 1,
            ..shape(
                "unknown api key",
                vec![("authorization", value(&format!("Bearer {}", unknown_key())))],
                Door::Refuses,
            )
        },
    ]
}

fn hook_post(headers: &[(&'static str, HeaderValue)], marked: bool) -> Request<Body> {
    let mut request = Request::post(HOOK_PATH).body(Body::empty()).unwrap();
    for (name, header) in headers {
        request.headers_mut().append(*name, header.clone());
    }
    if marked {
        request
            .headers_mut()
            .insert("x-gobby-hook-replay", HeaderValue::from_static("1"));
    }
    request
}

/// A bound worker whose front door resolves the synthetic key, `Open` when asked.
async fn door(open: bool) -> (Worker, FrontDoor, Arc<CountingResolver>) {
    let mut worker = Worker::listen().await;
    let resolver = Arc::new(CountingResolver {
        known_hash: api_key_format::hash(&known_key()),
        calls: AtomicUsize::new(0),
    });
    worker.state.auth = Arc::new(
        auth::AuthState::new(
            "test-secret".into(),
            Some(resolver.clone() as Arc<dyn auth::KeyResolver>),
            Default::default(),
        )
        .unwrap(),
    );
    worker.writer.bound(1);
    if open {
        worker.seal(true);
        assert!(worker.writer.slot_ok(1, RecoverySlot::DeadHandoffResume));
        assert!(worker.writer.worker_serving(1));
    }
    let table = RouteTable::new(&[], &Default::default(), &worker.state);
    let door = FrontDoor::new(worker.state.clone(), table);
    (worker, door, resolver)
}

async fn json(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn assert_missing_auth(response: Response<Body>, name: &str) -> (StatusCode, Value) {
    let refused = json(response).await;
    assert_eq!(refused.0, StatusCode::UNAUTHORIZED, "{name}");
    assert_eq!(refused.1["code"], "missing_auth", "{name}");
    refused
}

#[tokio::test]
async fn front_door_auth_answers_before_the_admission_gate_for_every_hook_credential() {
    for shape in shapes() {
        let name = shape.name;
        let (pending, pending_door, pending_keys) = door(false).await;
        let (open, open_door, open_keys) = door(true).await;

        let pending_response = pending_door
            .handle(
                hook_post(&shape.headers, false),
                pending.state.target,
                false,
            )
            .await;
        let open_response = open_door
            .handle(hook_post(&shape.headers, false), open.state.target, false)
            .await;
        pending.assert_no_connections();
        assert_eq!(pending_keys.calls(), shape.key_lookups, "{name}: Pending");
        assert_eq!(open_keys.calls(), pending_keys.calls(), "{name}: Open");
        match shape.door {
            Door::Refuses => {
                let refused = assert_missing_auth(pending_response, name).await;
                assert_eq!(refused, json(open_response).await, "{name}: as in Open");
                assert_eq!(open.writes.load(Ordering::SeqCst), 0, "{name}: Open");
            }
            Door::Passes => {
                unavailable(pending_response).await;
                assert_eq!(open_response.status(), StatusCode::OK, "{name}: Open");
                assert_eq!(open.writes.load(Ordering::SeqCst), 1, "{name}: Open");
            }
        }

        let marked = pending_door
            .handle(hook_post(&shape.headers, true), pending.state.target, false)
            .await;
        assert_eq!(
            pending_keys.calls(),
            2 * shape.key_lookups,
            "{name}: marked"
        );
        match shape.door {
            Door::Refuses => {
                assert_missing_auth(marked, name).await;
                pending.assert_no_connections();
            }
            Door::Passes => {
                assert_eq!(marked.status(), StatusCode::OK, "{name}: marked");
                assert_eq!(
                    pending.writes.load(Ordering::SeqCst),
                    1,
                    "{name}: marked forwarded once"
                );
            }
        }
    }
}
