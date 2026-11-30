//! The node side of `POST /api/nodes/admission`: the operation table, the wire contract
//! and the checker a node runs on the hub's answer before any local I/O.
//!
//! Every refusal is asserted with its exact status and code, and with a counting
//! files_home stub that must serve nothing. Only an admitted check reaches the stub.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use gobby_core::admission::{
    NodeAdmissionRequest, NodeAdmissionTransport, NodeAdmitted, NodeCredential, NodeCredentialKind,
    NodeTransportError, Refusal,
};
use gobby_core::route_family::BoxFut;
use gobby_projects::inventory::ROUTES;
use gobby_projects::node_admission::{
    Access, HUB_TIMEOUT, NODE_ADMISSION_OPERATIONS, NodeBody, NodeInbound, check, operation,
};
use serde_json::{Value, json};

/// The node's own machine, the one the hub must name in an admitted result.
const OWN_MACHINE: &str = "m-node";

/// The project the node request names.
const PROJECT: &str = "p-1";

/// The session a session-bound result names.
const SESSION: &str = "s-1";

/// What a scripted hub answers: a status and body, or a transport failure.
type Reply = Result<(StatusCode, Bytes), NodeTransportError>;

fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).expect("a valid status code")
}

fn reply(status: u16, body: &Value) -> Reply {
    Ok((status_code(status), Bytes::from(body.to_string())))
}

fn raw(status: u16, body: &str) -> Reply {
    Ok((status_code(status), Bytes::from(body.to_owned())))
}

/// The node's request for `kind`, naming the requested project.
fn request(kind: NodeCredentialKind) -> NodeAdmissionRequest {
    NodeAdmissionRequest {
        credential: NodeCredential {
            kind,
            sha256: "ab12".to_owned(),
        },
        operation: "files.read".to_owned(),
        project_id: PROJECT.to_owned(),
    }
}

/// A hub reply admitting the request with every required field present and matching.
fn admitted(class: &str, session: Option<&str>) -> Value {
    json!({
        "admitted": true,
        "class": class,
        "user_id": "u-1",
        "project_id": PROJECT,
        "session_id": session,
        "machine_id": OWN_MACHINE,
    })
}

/// A hub that answers from a script, one reply per call, and counts its calls. Once the
/// script runs out it fails as unavailable.
struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    calls: AtomicUsize,
}

impl Scripted {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            calls: AtomicUsize::new(0),
        }
    }

    fn one(reply: Reply) -> Self {
        Self::new(vec![reply])
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl NodeAdmissionTransport for Scripted {
    fn admit<'a>(&'a self, _request: &'a NodeAdmissionRequest) -> BoxFut<'a, Reply> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self.replies.lock().expect("the script lock").pop_front();
            next.unwrap_or(Err(NodeTransportError::Unavailable))
        })
    }
}

/// A hub that never answers, so only the checker's own bound ends the call.
struct Silent;

impl NodeAdmissionTransport for Silent {
    fn admit<'a>(&'a self, _request: &'a NodeAdmissionRequest) -> BoxFut<'a, Reply> {
        Box::pin(std::future::pending())
    }
}

/// The inbound request the node serves, owned so a test can edit it before the check.
#[derive(Default)]
struct Inbound {
    headers: HeaderMap,
    query: Option<String>,
    body: Option<Value>,
    unparsed: bool,
}

impl Inbound {
    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers
            .append(name, HeaderValue::from_str(value).expect("a header value"));
        self
    }

    fn query(mut self, query: &str) -> Self {
        self.query = Some(query.to_owned());
        self
    }

    fn body(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    /// A body as raw bytes on the wire, the way a node handler receives it.
    fn raw_body(mut self, raw: &str) -> Self {
        self.body = Some(serde_json::from_str(raw).expect("a JSON body"));
        self
    }

    /// A non-empty body that is not JSON.
    fn unparsed_body(mut self) -> Self {
        self.unparsed = true;
        self
    }

    fn view(&self) -> NodeInbound<'_> {
        let body = if self.unparsed {
            NodeBody::Unparsed
        } else {
            match &self.body {
                Some(body) => NodeBody::Json(body),
                None => NodeBody::Absent,
            }
        };
        NodeInbound {
            headers: &self.headers,
            query: self.query.as_deref(),
            body,
        }
    }
}

/// The counting files_home stub: the number of files it has served.
#[derive(Default)]
struct FilesHome {
    served: AtomicUsize,
}

impl FilesHome {
    fn serve(&self) {
        self.served.fetch_add(1, Ordering::SeqCst);
    }

    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

/// The only way the stub serves: it runs only for an admitted check.
fn serve_if_admitted(
    checked: Result<NodeAdmitted, Refusal>,
    home: &FilesHome,
) -> Result<(), Refusal> {
    checked?;
    home.serve();
    Ok(())
}

/// Checks one node request on `transport` and serves it through the stub when admitted.
async fn decide(
    transport: &dyn NodeAdmissionTransport,
    kind: NodeCredentialKind,
    inbound: &Inbound,
    home: &FilesHome,
) -> Result<(), Refusal> {
    let checked = check(transport, OWN_MACHINE, &inbound.view(), &request(kind)).await;
    serve_if_admitted(checked, home)
}

/// Asserts a refusal with `status` and `code`, and that the stub served nothing.
#[track_caller]
fn assert_refused(result: Result<(), Refusal>, status: u16, code: Option<&str>, home: &FilesHome) {
    let refusal = result.expect_err("the request is refused");
    assert_eq!(refusal.status, status_code(status));
    assert_eq!(refusal.code, code);
    assert_eq!(home.served(), 0, "a refusal performs no local I/O");
}

/// Asserts the request was admitted and served exactly once.
#[track_caller]
fn assert_served(result: Result<(), Refusal>, home: &FilesHome) {
    result.expect("the request is admitted");
    assert_eq!(home.served(), 1, "an admitted request is served once");
}

#[tokio::test]
async fn transport_failures_refuse_as_unavailable() {
    for error in [
        NodeTransportError::Unavailable,
        NodeTransportError::Timeout,
        NodeTransportError::Other("connection reset".to_owned()),
    ] {
        let transport = Scripted::one(Err(error));
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::ApiKey,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 503, Some("hub_unavailable"), &home);
        assert_eq!(transport.calls(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn silent_hub_is_refused_after_the_ten_second_bound() {
    assert_eq!(HUB_TIMEOUT, Duration::from_secs(10));
    let home = FilesHome::default();
    let started = tokio::time::Instant::now();
    let result = decide(
        &Silent,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &home,
    )
    .await;
    assert!(
        started.elapsed() >= HUB_TIMEOUT,
        "the checker waits for the bound"
    );
    assert_refused(result, 503, Some("hub_unavailable"), &home);
}

#[tokio::test]
async fn hub_server_errors_refuse_as_unavailable() {
    let owner_python = json!({"error": "owner is Python", "code": "owner_python"});
    let resolver = json!({"error": "resolver down", "code": "key_resolver_unavailable"});
    for answer in [
        raw(500, ""),
        reply(503, &owner_python),
        reply(503, &resolver),
    ] {
        let transport = Scripted::one(answer);
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 503, Some("hub_unavailable"), &home);
    }
}

#[tokio::test]
async fn hub_4xx_refusals_pass_their_status_and_code_through() {
    let cases = [
        (
            reply(
                403,
                &json!({"error": "Browser authority refused", "code": "browser_authority_refused"}),
            ),
            403,
            Some("browser_authority_refused"),
        ),
        (reply(404, &json!({"detail": "Not Found"})), 404, None),
        (
            reply(
                400,
                &json!({"error": "Unknown field", "code": "unknown_field"}),
            ),
            400,
            Some("unknown_field"),
        ),
        (
            reply(
                400,
                &json!({"error": "Invalid request", "code": "invalid_request"}),
            ),
            400,
            Some("invalid_request"),
        ),
        (
            reply(
                413,
                &json!({"error": "Payload too large", "code": "payload_too_large"}),
            ),
            413,
            Some("payload_too_large"),
        ),
    ];
    for (answer, status, code) in cases {
        let transport = Scripted::one(answer);
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, status, code, &home);
    }
}

#[tokio::test]
async fn undecodable_hub_4xx_refuses_as_unavailable() {
    for answer in [
        raw(400, "not json"),
        reply(403, &json!({"code": "browser_authority_refused"})),
        reply(
            403,
            &json!({"error": "refused", "code": "a_code_the_hub_never_sends"}),
        ),
    ] {
        let transport = Scripted::one(answer);
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::ApiKey,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 503, Some("hub_unavailable"), &home);
    }
}

#[tokio::test]
async fn malformed_success_refuses_as_unavailable() {
    for answer in [
        raw(200, "<html>not admission</html>"),
        reply(200, &json!([true])),
        reply(200, &json!({})),
        reply(200, &json!({"admitted": "yes"})),
        reply(200, &json!({"machine_id": OWN_MACHINE})),
    ] {
        let transport = Scripted::one(answer);
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::ApiKey,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 503, Some("hub_unavailable"), &home);
    }
}

#[tokio::test]
async fn admitted_reply_needs_every_required_field() {
    for field in ["class", "user_id", "project_id", "session_id", "machine_id"] {
        let mut body = admitted("operator", None);
        assert!(
            body.as_object_mut()
                .expect("an object")
                .remove(field)
                .is_some(),
            "{field} is part of the reply"
        );
        let transport = Scripted::one(reply(200, &body));
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::ApiKey,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 503, Some("hub_unavailable"), &home);
    }
}

#[tokio::test]
async fn admitted_reply_rejects_a_wrong_typed_field() {
    let wrong = [
        ("class", json!(5)),
        ("user_id", json!(7)),
        ("project_id", Value::Null),
        ("session_id", json!(true)),
        ("machine_id", Value::Null),
    ];
    for (field, value) in wrong {
        let mut body = admitted("operator", None);
        body[field] = value;
        let transport = Scripted::one(reply(200, &body));
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::ApiKey,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 503, Some("hub_unavailable"), &home);
    }
}

#[tokio::test]
async fn admitted_reply_rejects_an_unknown_field() {
    let mut body = admitted("operator", None);
    body["role"] = json!("owner");
    let transport = Scripted::one(reply(200, &body));
    let home = FilesHome::default();
    let result = decide(
        &transport,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &home,
    )
    .await;
    assert_refused(result, 503, Some("hub_unavailable"), &home);
}

#[tokio::test]
async fn sparse_refusal_is_node_admission_refused() {
    for answer in [
        reply(200, &json!({"admitted": false, "machine_id": OWN_MACHINE})),
        reply(200, &json!({"admitted": false})),
    ] {
        let transport = Scripted::one(answer);
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::SessionCookie,
            &Inbound::default(),
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_refused"), &home);
    }
}

#[tokio::test]
async fn result_for_another_machine_is_refused() {
    let mut body = admitted("operator", None);
    body["machine_id"] = json!("m-other");
    let transport = Scripted::one(reply(200, &body));
    let home = FilesHome::default();
    let result = decide(
        &transport,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_mismatch"), &home);
}

#[tokio::test]
async fn result_for_another_project_is_refused() {
    let mut body = admitted("operator", None);
    body["project_id"] = json!("p-2");
    let transport = Scripted::one(reply(200, &body));
    let home = FilesHome::default();
    let result = decide(
        &transport,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_mismatch"), &home);
}

#[tokio::test]
async fn browser_testing_result_without_a_session_is_refused() {
    let transport = Scripted::one(reply(200, &admitted("browser_testing", None)));
    let home = FilesHome::default();
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &Inbound::default(),
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_mismatch"), &home);
}

#[tokio::test]
async fn session_header_that_differs_is_refused() {
    let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
    let home = FilesHome::default();
    let inbound = Inbound::default().header("x-gobby-session-id", "s-2");
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &inbound,
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_mismatch"), &home);
}

#[tokio::test]
async fn conflicting_session_headers_are_refused() {
    let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .header("x-gobby-session-id", SESSION)
        .header("x-gobby-session-id", "s-2");
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &inbound,
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_mismatch"), &home);
}

#[tokio::test]
async fn query_session_selector_that_differs_is_refused() {
    for key in ["session_id", "sessionId", "conversation_id"] {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let inbound = Inbound::default().query(&format!("{key}=s-2"));
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn body_session_selector_that_differs_is_refused() {
    let bodies = [
        json!({"sessionId": "s-2"}),
        json!({"items": [{"conversation_id": "s-2"}]}),
    ];
    for body in bodies {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let inbound = Inbound::default().body(body);
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn project_selector_that_differs_is_refused_for_a_session_bound_result() {
    let query = Inbound::default().query("project_id=p-2");
    let header = Inbound::default().header("x-gobby-project-id", "p-2");
    for inbound in [query, header] {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound.header("x-gobby-session-id", SESSION),
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

/// Node requests that each name another project, one for every selector form the checker reads.
fn other_project_inbounds() -> Vec<Inbound> {
    vec![
        Inbound::default().query("project_id=p-2"),
        Inbound::default().query("projectId=p-2"),
        Inbound::default().header("x-gobby-project-id", "p-2"),
        Inbound::default().header("x-gobby-caller-project-id", "p-2"),
        Inbound::default().body(json!({"projectId": "p-2"})),
        Inbound::default().body(json!({"items": [{"project_id": "p-2"}]})),
    ]
}

#[tokio::test]
async fn unbound_result_with_a_differing_project_selector_is_refused() {
    let unbound = [
        (NodeCredentialKind::ApiKey, "operator"),
        (NodeCredentialKind::SessionCookie, "browser"),
    ];
    for (kind, class) in unbound {
        for inbound in other_project_inbounds() {
            let transport = Scripted::one(reply(200, &admitted(class, None)));
            let home = FilesHome::default();
            let result = decide(&transport, kind, &inbound, &home).await;
            assert_refused(result, 403, Some("node_admission_mismatch"), &home);
        }
    }
}

#[tokio::test]
async fn conflicting_query_session_selectors_are_refused() {
    for query in [
        "session_id=s-1&session_id=s-2",
        "session_id=s-2&session_id=s-1",
    ] {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let inbound = Inbound::default().query(query);
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn conflicting_body_session_selectors_are_refused() {
    // A JSON object holds one value per key, so a repeated body key cannot be sent. The
    // conflict is a nested selector against the top-level one, or a body against a header.
    let cases = [
        Inbound::default().body(json!({
            "session_id": SESSION,
            "items": [{"conversation_id": "s-2"}],
        })),
        Inbound::default()
            .header("x-gobby-session-id", "s-2")
            .body(json!({"session_id": SESSION})),
    ];
    for inbound in cases {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn repeated_body_selector_members_are_refused_in_either_order() {
    // JSON text can repeat an object member. A parse that keeps one of the values would
    // discard the conflict before the check, so every order, at any depth, is refused,
    // including a selector inside a repeated member that a later repeat displaces.
    let raws = [
        r#"{"session_id": "s-1", "session_id": "s-2"}"#,
        r#"{"session_id": "s-2", "session_id": "s-1"}"#,
        r#"{"items": [{"conversation_id": "s-1", "conversation_id": "s-2"}]}"#,
        r#"{"items": [{"conversation_id": "s-2", "conversation_id": "s-1"}]}"#,
        r#"{"project_id": "p-1", "project_id": "p-2"}"#,
        r#"{"project_id": "p-2", "project_id": "p-1"}"#,
        r#"{"meta": {"session_id": "s-2"}, "meta": {"session_id": "s-1"}}"#,
    ];
    for raw in raws {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let inbound = Inbound::default()
            .header("content-type", "application/json")
            .raw_body(raw);
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn repeated_equal_selectors_and_unrelated_repeated_members_are_admitted() {
    // Only a conflict is refused: a selector repeated with the admitted value, and a
    // repeated member that names no selector, pass as they do under `json.loads`.
    let raws = [
        r#"{"session_id": "s-1", "session_id": "s-1"}"#,
        r#"{"project_id": "p-1", "items": [{"project_id": "p-1", "project_id": "p-1"}]}"#,
        r#"{"path": "a.txt", "path": "b.txt", "session_id": "s-1"}"#,
    ];
    for raw in raws {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let inbound = Inbound::default()
            .header("content-type", "application/json")
            .raw_body(raw);
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_served(result, &home);
    }
}

#[tokio::test]
async fn session_bound_body_needs_a_json_media_type_and_an_object() {
    // R20's body rule for a session-bound result: a non-empty body has an application
    // media type whose subtype is json or ends in +json, and it parses as a JSON object.
    let object = r#"{"session_id": "s-1", "project_id": "p-1"}"#;
    let cases = [
        (None, object),
        (Some("text/plain"), object),
        (Some("application/x-www-form-urlencoded"), object),
        (Some("application/json"), r#"[{"session_id": "s-1"}]"#),
        (Some("application/json"), r#""s-1""#),
    ];
    for (content_type, raw) in cases {
        let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
        let home = FilesHome::default();
        let mut inbound = Inbound::default();
        if let Some(content_type) = content_type {
            inbound = inbound.header("content-type", content_type);
        }
        let inbound = inbound.raw_body(raw);
        let result = decide(
            &transport,
            NodeCredentialKind::BrowserTestingCookie,
            &inbound,
            &home,
        )
        .await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn caller_project_header_that_differs_is_refused_for_a_session_bound_result() {
    let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .header("x-gobby-session-id", SESSION)
        .header("x-gobby-caller-project-id", "p-2");
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &inbound,
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_mismatch"), &home);
}

#[tokio::test]
async fn admitted_false_with_a_full_body_is_node_admission_refused() {
    let body = json!({
        "admitted": false,
        "class": "browser_testing",
        "user_id": "u-1",
        "project_id": PROJECT,
        "session_id": SESSION,
        "machine_id": OWN_MACHINE,
    });
    let transport = Scripted::one(reply(200, &body));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .header("x-gobby-session-id", SESSION)
        .query("session_id=s-1&project_id=p-1")
        .body(json!({"session_id": SESSION, "project_id": PROJECT}));
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &inbound,
        &home,
    )
    .await;
    assert_refused(result, 403, Some("node_admission_refused"), &home);
    assert_eq!(transport.calls(), 1, "one hub call per check");
}

#[tokio::test]
async fn unbound_admission_with_matching_project_selectors_is_served_once() {
    let transport = Scripted::one(reply(200, &admitted("operator", None)));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .query("project_id=p-1&projectId=p-1")
        .header("x-gobby-project-id", PROJECT)
        .header("x-gobby-caller-project-id", PROJECT)
        .body(json!({"project_id": PROJECT, "items": [{"projectId": PROJECT}]}));
    let result = decide(&transport, NodeCredentialKind::ApiKey, &inbound, &home).await;
    assert_served(result, &home);
}

#[tokio::test]
async fn unbound_admission_does_not_read_session_selectors() {
    let transport = Scripted::one(reply(200, &admitted("operator", None)));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .header("x-gobby-session-id", "s-2")
        .query("session_id=s-2")
        .body(json!({"sessionId": "s-2"}));
    let result = decide(&transport, NodeCredentialKind::ApiKey, &inbound, &home).await;
    assert_served(result, &home);
}

#[tokio::test]
async fn unparsed_body_is_refused_for_every_admitted_result() {
    // The project check reads the body for every admitted result, so a body that is not
    // JSON cannot be shown to name no other project, bound to a session or not.
    let results = [
        (NodeCredentialKind::ApiKey, "operator", None),
        (NodeCredentialKind::SessionCookie, "browser", None),
        (
            NodeCredentialKind::BrowserTestingCookie,
            "browser_testing",
            Some(SESSION),
        ),
    ];
    for (kind, class, session) in results {
        let transport = Scripted::one(reply(200, &admitted(class, session)));
        let home = FilesHome::default();
        let mut inbound = Inbound::default().unparsed_body();
        if let Some(session) = session {
            inbound = inbound.header("x-gobby-session-id", session);
        }
        let result = decide(&transport, kind, &inbound, &home).await;
        assert_refused(result, 403, Some("node_admission_mismatch"), &home);
    }
}

#[tokio::test]
async fn repeated_equal_session_headers_are_admitted() {
    let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .header("x-gobby-session-id", SESSION)
        .header("x-gobby-session-id", SESSION);
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &inbound,
        &home,
    )
    .await;
    assert_served(result, &home);
}

#[tokio::test]
async fn matching_session_bound_request_is_served_once() {
    let transport = Scripted::one(reply(200, &admitted("browser_testing", Some(SESSION))));
    let home = FilesHome::default();
    let inbound = Inbound::default()
        .header("x-gobby-session-id", SESSION)
        .query("session_id=s-1&project_id=p-1")
        .body(json!({"session_id": SESSION, "project_id": PROJECT}));
    let result = decide(
        &transport,
        NodeCredentialKind::BrowserTestingCookie,
        &inbound,
        &home,
    )
    .await;
    assert_served(result, &home);
    assert_eq!(transport.calls(), 1, "one hub call per check");
}

#[tokio::test]
async fn unbound_admission_is_served_once() {
    let transport = Scripted::one(reply(200, &admitted("operator", None)));
    let home = FilesHome::default();
    let result = decide(
        &transport,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &home,
    )
    .await;
    assert_served(result, &home);
}

#[tokio::test]
async fn a_hub_that_stopped_answering_gets_no_cached_admission() {
    let transport = Scripted::new(vec![
        reply(200, &admitted("operator", None)),
        Err(NodeTransportError::Unavailable),
    ]);
    let home = FilesHome::default();
    let first = decide(
        &transport,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &home,
    )
    .await;
    assert_served(first, &home);
    let later = FilesHome::default();
    let second = decide(
        &transport,
        NodeCredentialKind::ApiKey,
        &Inbound::default(),
        &later,
    )
    .await;
    assert_refused(second, 503, Some("hub_unavailable"), &later);
    assert_eq!(home.served(), 1, "the earlier success is not reused");
}

#[test]
fn operations_are_pinned_to_routes() {
    let table: Vec<(&str, &str, &str, Access)> = NODE_ADMISSION_OPERATIONS
        .iter()
        .map(|op| (op.id, op.method, op.path, op.access))
        .collect();
    assert_eq!(
        table,
        vec![
            ("files.tree", "GET", "/api/files/tree", Access::Read),
            ("files.read", "GET", "/api/files/read", Access::Read),
            ("files.image", "GET", "/api/files/image", Access::Read),
            (
                "files.git_status",
                "GET",
                "/api/files/git-status",
                Access::Read
            ),
            ("files.git_diff", "GET", "/api/files/git-diff", Access::Read),
            ("files.write", "POST", "/api/files/write", Access::Write),
        ],
        "exactly the six node-local file operations, in this order"
    );

    let ids: BTreeSet<&str> = NODE_ADMISSION_OPERATIONS.iter().map(|op| op.id).collect();
    assert_eq!(ids.len(), NODE_ADMISSION_OPERATIONS.len(), "ids are unique");

    for op in NODE_ADMISSION_OPERATIONS {
        assert!(
            ROUTES
                .iter()
                .any(|row| row.method == op.method && row.path == op.path),
            "{} is a ROUTES row",
            op.id
        );
    }
    assert_eq!(
        NODE_ADMISSION_OPERATIONS
            .iter()
            .filter(|op| op.access == Access::Write)
            .map(|op| op.id)
            .collect::<Vec<_>>(),
        vec!["files.write"],
        "only files.write writes"
    );

    assert_eq!(
        operation("files.write").map(|op| op.access),
        Some(Access::Write)
    );
    assert_eq!(operation("files.delete"), None, "an unknown id has no row");
}

#[test]
fn request_refuses_unknown_and_identity_fields() {
    let base = json!({
        "credential": {"kind": "api_key", "sha256": "ab12"},
        "operation": "files.read",
        "project_id": PROJECT,
    });
    assert!(serde_json::from_value::<NodeAdmissionRequest>(base.clone()).is_ok());

    for kind in ["api_key", "session_cookie", "browser_testing_cookie"] {
        let mut body = base.clone();
        body["credential"]["kind"] = json!(kind);
        assert!(
            serde_json::from_value::<NodeAdmissionRequest>(body).is_ok(),
            "{kind} is a credential kind"
        );
    }
    let mut body = base.clone();
    body["credential"]["kind"] = json!("cookie");
    assert!(serde_json::from_value::<NodeAdmissionRequest>(body).is_err());

    for field in ["machine_id", "session_id", "method", "path"] {
        let mut body = base.clone();
        body[field] = json!("forged");
        assert!(
            serde_json::from_value::<NodeAdmissionRequest>(body).is_err(),
            "{field} is refused, not ignored"
        );
    }
    let mut body = base;
    body["credential"]["machine_id"] = json!(OWN_MACHINE);
    assert!(
        serde_json::from_value::<NodeAdmissionRequest>(body).is_err(),
        "a credential field beyond kind and sha256 is refused"
    );
}
