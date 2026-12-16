use super::{
    Body, FrontDoorState, JSON, Method, Request, RouteBackend, RouteFamily, RouteTable, StatusCode,
    TIMEOUT, WRITE_OK, compare_state, json, python, records, reply,
};
use axum::Router;
use axum::routing::{get, post};
use gobby_agents::attention_family::AttentionFamily;
use gobby_daemon::front_door::browser_testing::ObservedPeer;
use http_body_util::BodyExt;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const ROSTER: &str = "/api/attention/roster";
const CREDENTIAL: &str = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCD";
const WRITES: [(&str, &[u8]); 3] = [
    (
        "/api/attention/session:00000000-0000-4000-8000-000000000001/metadata",
        br#"{"text":"working","ttl_ms":1000}"#,
    ),
    (
        "/api/attention/session:00000000-0000-4000-8000-000000000001/seen",
        br#"{"attention_id":"episode-python"}"#,
    ),
    (
        "/api/attention/session:00000000-0000-4000-8000-000000000001/respond",
        br#"{"attention_id":"episode-python","fingerprint":"fixture","answer":{"text":"yes"}}"#,
    ),
];
static NATIVE_WRITES: AtomicUsize = AtomicUsize::new(0);
static ATTENTION_FAMILY: OnceLock<AttentionFamily> = OnceLock::new();

pub(super) const PROXIED_ROSTER: &str = r#"{
    "epoch":"6eb28670-7d2c-4231-9019-0e8a3bafe4f7","seq":11,"entries":[{
        "entry_id":"session:fixture","attention":{
            "attention_id":"episode-python","since":"2026-12-16T19:00:00Z",
            "seen_at":"2026-12-16T19:00:01Z","payload":{"since":"stable"}
        }
    }]
}"#;

const NATIVE_ROSTER: &str = r#"{
    "epoch":"b23a4505-83c3-43e5-990f-6d8ba7903941","seq":2,"entries":[{
        "entry_id":"session:fixture","attention":{
            "attention_id":"episode-rust","since":"2026-12-16T19:00:02Z",
            "seen_at":"2026-12-16T19:00:03Z","payload":{"since":"stable"}
        }
    }]
}"#;

struct RosterFixture;

impl RouteFamily<FrontDoorState> for RosterFixture {
    fn name(&self) -> &'static str {
        "attention"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/attention"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route(
                ROSTER,
                get(|uri: axum::http::Uri| async move {
                    let body = match uri.query() {
                        Some("stable-mismatch") => NATIVE_ROSTER.replace("stable", "changed"),
                        Some("null-marker") => {
                            NATIVE_ROSTER.replace("\"2026-12-16T19:00:03Z\"", "null")
                        }
                        _ => NATIVE_ROSTER.to_owned(),
                    };
                    ([(axum::http::header::CONTENT_TYPE, JSON)], body)
                }),
            )
            .route(
                "/api/attention/{entry}/{action}",
                post(|| async {
                    NATIVE_WRITES.fetch_add(1, Ordering::SeqCst);
                    reply(StatusCode::IM_A_TEAPOT, JSON, "{}")
                }),
            )
    }
}

fn attention_state(
    backend: std::net::SocketAddr,
    home: &Path,
    family: &'static dyn RouteFamily<FrontDoorState>,
) -> (FrontDoorState, RouteTable) {
    let mut credential = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join("break_glass"))
        .expect("credential file");
    credential
        .write_all(CREDENTIAL.as_bytes())
        .expect("credential contents");
    let (state, _) = compare_state(backend, home);
    let state = state.with_credential_home(home.to_owned());
    let modes = BTreeMap::from([(family.name().to_owned(), RouteBackend::Compare)]);
    let table = RouteTable::new(&[family], &modes, &state);
    (state, table)
}

async fn send_attention(
    table: &RouteTable,
    state: &FrontDoorState,
    method: Method,
    target: &str,
    body: &'static [u8],
) -> (StatusCode, bytes::Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(target)
        .header("host", "localhost")
        .header("x-gobby-break-glass", CREDENTIAL)
        .extension(ObservedPeer(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            8080,
        ))))
        .body(Body::from(body))
        .expect("request");
    let response = tokio::time::timeout(TIMEOUT, table.dispatch(state, request))
        .await
        .expect("attention Compare dispatch timed out");
    let status = response.status();
    let body = response.into_body().collect().await.expect("response body");
    (status, body.to_bytes())
}

#[tokio::test]
async fn roster_compare_normalizes_only_cursor_clock_and_episode_id() {
    let (backend, _) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = attention_state(backend, home.path(), &RosterFixture);

    for target in [
        ROSTER,
        "/api/attention/roster?stable-mismatch",
        "/api/attention/roster?null-marker",
    ] {
        let (status, body) = send_attention(&table, &state, Method::GET, target, b"").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), PROXIED_ROSTER.as_bytes());
    }
    let rows: Vec<_> = records(home.path())
        .iter()
        .map(|row| json!([row["outcome"], row["detail"], row["native_status"]]))
        .collect();
    assert_eq!(
        rows,
        [
            json!(["match", null, 200]),
            json!(["diff", "/entries/0/attention/payload/since", 200]),
            json!(["diff", "/entries/0/attention/seen_at", 200]),
        ]
    );
}

#[tokio::test]
async fn compare_roster_read_reaches_the_dormant_native_handler() {
    let (backend, _) = python().await;
    let home = tempfile::tempdir().expect("home");
    let family = ATTENTION_FAMILY.get_or_init(|| AttentionFamily::new(None));
    let (state, table) = attention_state(backend, home.path(), family);

    let (status, body) = send_attention(&table, &state, Method::GET, ROSTER, b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), PROXIED_ROSTER.as_bytes());
    let rows = records(home.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["native_status"], 503,
        "native handler reports the missing store"
    );
    assert_eq!(rows[0]["detail"], "status");
}

#[tokio::test]
async fn compare_attention_mutations_call_python_only() {
    let (backend, seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = attention_state(backend, home.path(), &RosterFixture);

    for (path, payload) in WRITES {
        let (status, body) = send_attention(&table, &state, Method::POST, path, payload).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body.as_ref(), WRITE_OK.as_bytes());
    }
    assert_eq!(NATIVE_WRITES.load(Ordering::SeqCst), 0);
    let received = seen.lock().expect("proxy requests");
    let expected =
        WRITES.map(|(path, payload)| ("POST".to_owned(), path.to_owned(), payload.to_vec()));
    assert_eq!(received.as_slice(), expected.as_slice());
    let rows = records(home.path());
    assert_eq!(rows.len(), WRITES.len());
    assert!(rows.iter().all(|row| row["native_status"].is_null()));
}
