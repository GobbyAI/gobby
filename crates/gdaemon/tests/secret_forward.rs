//! A secret save that names a project never reaches Python.
//!
//! Python's `POST /api/config/secrets` ignores `project_id` and saves the global secret, so a
//! save for one project that reached it would overwrite the secret every project falls back to.
//! Only the runtime family's native handler, on a Native route that claims the caller, saves a
//! project's own secret. Every other path to Python refuses such a save before forwarding it:
//! a Proxy route, a Compare route, and a Native route that does not claim the caller. The same
//! holds for any `project_id` that is not absent, null or the global project's id, for a body
//! that cannot be read as a JSON object, and for a body too large to inspect. A stub backend
//! records every forward, so "never reached" is observed.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::FrontDoor;
use gobby_runtime::RuntimeFamily;
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::a1_native_replay::{bearer, hub_door, in_fresh_run, run_pool};
use super::admission_runtime_public::{door, home, recording_backend, take_forwarded};

const SECRETS: &str = "/api/config/secrets";
const HOST: &str = "127.0.0.1:60887";
const PEER: &str = "127.0.0.1:4100";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
const PROJECT: &str = "21000000-0000-4000-8000-000000000009";
/// One byte over the native handler's body limit, which is axum's default.
const OVERSIZED: usize = 2 * 1024 * 1024 + 1;

/// The fixed answer to a save that must not reach Python. It repeats nothing of the request.
fn scoped_refusal() -> (u16, Value) {
    (
        400,
        json!({"detail": "A project-scoped secret save is served natively only"}),
    )
}

fn too_large() -> (u16, Value) {
    (413, json!({"detail": "Request body too large"}))
}

/// Save bodies that keep today's path to Python: no project, or the global one.
fn global_saves() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("absent", br#"{"name": "k", "value": "v"}"#.to_vec()),
        (
            "null",
            br#"{"name": "k", "value": "v", "project_id": null}"#.to_vec(),
        ),
        (
            "global",
            format!(r#"{{"name": "k", "value": "v", "project_id": "{GLOBAL_PROJECT_ID}"}}"#)
                .into_bytes(),
        ),
    ]
}

/// Save bodies with an explicit selector that is not the global scope, and a body that cannot
/// be read, whose selector might name a project.
fn scoped_saves() -> Vec<(&'static str, Vec<u8>)> {
    let project = format!(r#""{PROJECT}""#);
    let mut saves: Vec<(&'static str, Vec<u8>)> = [
        ("project", project.as_str()),
        ("malformed", r#""mine""#),
        ("empty", r#""""#),
        ("number", "1"),
        ("boolean", "true"),
        ("list", "[]"),
        ("object", "{}"),
    ]
    .into_iter()
    .map(|(label, selector)| {
        let body = format!(r#"{{"name": "k", "value": "v", "project_id": {selector}}}"#);
        (label, body.into_bytes())
    })
    .collect();
    saves.push(("unreadable", b"not json".to_vec()));
    saves
}

/// A save of exactly [`OVERSIZED`] bytes.
fn oversized() -> Vec<u8> {
    let close = br#""}"#;
    let mut body = br#"{"name": "k", "value": ""#.to_vec();
    body.resize(OVERSIZED - close.len(), b'a');
    body.extend_from_slice(close);
    body
}

/// A pool whose every connection attempt fails: nothing here reads the database.
fn unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-secret-forward-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

/// One save through `door`: the status and the JSON body, or the text of a body that is not JSON.
async fn save(door: &FrontDoor, body: Vec<u8>, headers: &[(String, String)]) -> (u16, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(SECRETS)
        .body(Body::from(body))
        .expect("a request");
    let map = request.headers_mut();
    map.insert("host", HeaderValue::from_static(HOST));
    map.insert("content-type", HeaderValue::from_static("application/json"));
    for (name, value) in headers {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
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

/// A caller no route claims reaches Python under every backend, so the refusal holds under
/// each one.
#[tokio::test]
async fn unclaimed_scoped_saves_never_reach_python() {
    let (target, seen) = recording_backend().await;
    let home = home();
    for backend in [
        RouteBackend::Proxy,
        RouteBackend::Compare,
        RouteBackend::Native,
    ] {
        let family: &'static RuntimeFamily = Box::leak(Box::new(RuntimeFamily::new(
            unreachable_pool(),
            home.path().to_owned(),
        )));
        let door = door(target, &home, family, backend);
        for (label, body) in global_saves() {
            save(&door, body.clone(), &[]).await;
            assert!(
                take_forwarded(&seen) == vec![(SECRETS.to_owned(), body)],
                "{backend:?}, {label}: the save is not forwarded once, unchanged"
            );
        }
        for (label, body) in scoped_saves() {
            let answer = save(&door, body, &[]).await;
            assert!(
                take_forwarded(&seen).is_empty(),
                "{backend:?}, {label}: the save reached Python"
            );
            assert!(
                answer == scoped_refusal(),
                "{backend:?}, {label}: the save is not refused with the fixed answer"
            );
        }
        let answer = save(&door, oversized(), &[]).await;
        assert!(
            take_forwarded(&seen).is_empty(),
            "{backend:?}: an oversized save reached Python"
        );
        assert!(
            answer == too_large(),
            "{backend:?}: an oversized save is not refused with the fixed answer"
        );
    }
}

/// A save that asks for an upgrade is spliced to Python past the routing table, and Python
/// serves a request it does not upgrade as a plain one, so the refusal holds there too.
#[tokio::test]
async fn upgrade_scoped_saves_never_reach_python() {
    let (target, seen) = recording_backend().await;
    let home = home();
    let family: &'static RuntimeFamily = Box::leak(Box::new(RuntimeFamily::new(
        unreachable_pool(),
        home.path().to_owned(),
    )));
    let door = door(target, &home, family, RouteBackend::Proxy);
    let upgrade = [
        ("connection".to_owned(), "upgrade".to_owned()),
        ("upgrade".to_owned(), "h2c".to_owned()),
    ];
    for (label, body) in scoped_saves() {
        let answer = save(&door, body, &upgrade).await;
        assert!(
            take_forwarded(&seen).is_empty(),
            "{label}: the upgrade save reached Python"
        );
        assert!(
            answer == scoped_refusal(),
            "{label}: the upgrade save is not refused with the fixed answer"
        );
    }
}

/// What a native save's answer says of the secret besides its id, description and times.
fn saved_as((status, body): &(u16, Value)) -> (u16, Value) {
    let secret = &body["secret"];
    (
        *status,
        json!({
            "ok": body["ok"],
            "name": secret["name"],
            "project_id": secret["project_id"],
            "scope": secret["scope"],
        }),
    )
}

/// An operator the runtime family claims: Compare still forwards its writes, so the refusal
/// holds there; Native serves the save itself, writes the project's own row and never forwards
/// it.
#[test]
fn claimed_scoped_saves_never_reach_python() {
    let global = br#"{"name": "k", "value": "v"}"#.to_vec();
    let observed = in_fresh_run(None, async |run| {
        let (target, seen) = recording_backend().await;
        let pool = run_pool(run.run_url);
        let operator = [bearer(run.operator)];
        let project =
            format!(r#"{{"name": "k", "value": "v", "project_id": "{PROJECT}"}}"#).into_bytes();
        run.db
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'secret-forward')",
                &[&PROJECT],
            )
            .await
            .map_err(|error| error.to_string())?;

        let compare = hub_door(&pool, run.home, &[], target, RouteBackend::Compare);
        let compare_scoped = save(&compare, project.to_vec(), &operator).await;
        let compare_scoped_forwards = take_forwarded(&seen);
        save(&compare, global.clone(), &operator).await;
        let compare_global_forwards = take_forwarded(&seen);

        let native = hub_door(&pool, run.home, &[], target, RouteBackend::Native);
        let native_scoped = save(&native, project.to_vec(), &operator).await;
        let native_scoped_forwards = take_forwarded(&seen);
        let rows = run
            .db
            .query(
                "SELECT project_id::text FROM secrets WHERE name = 'k' ORDER BY project_id",
                &[],
            )
            .await
            .map_err(|error| error.to_string())?;
        let scopes: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        Ok((
            compare_scoped,
            compare_scoped_forwards,
            compare_global_forwards,
            native_scoped,
            native_scoped_forwards,
            scopes,
        ))
    });
    let (
        compare_scoped,
        compare_scoped_forwards,
        compare_global_forwards,
        native_scoped,
        native_scoped_forwards,
        scopes,
    ) = observed;
    assert!(
        compare_scoped_forwards.is_empty(),
        "Compare: the scoped save reached Python"
    );
    assert!(
        compare_scoped == scoped_refusal(),
        "Compare: the scoped save is not refused with the fixed answer"
    );
    assert!(
        compare_global_forwards == vec![(SECRETS.to_owned(), global)],
        "Compare: the global save is not forwarded once, unchanged"
    );
    assert!(
        native_scoped_forwards.is_empty(),
        "Native: the claimed save reached Python"
    );
    assert!(
        saved_as(&native_scoped)
            == (
                200,
                json!({"ok": true, "name": "k", "project_id": PROJECT, "scope": "project"}),
            ),
        "Native: the claimed save is not served as the project's own secret"
    );
    assert!(
        scopes == vec![PROJECT.to_owned()],
        "Native: the saved rows are not exactly the project's own"
    );
}
