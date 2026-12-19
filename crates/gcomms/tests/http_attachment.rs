//! `POST /api/comms/attachment` answers as Python's route does
//! (`src/gobby/servers/routes/communications.py`, `send_attachment`), replaying the recorded
//! cases (`tests/contracts/v3/comms_attachment.json`, `comms_ext_attachment_bad_filename`,
//! `comms_ext_attachment_oversize`, `comms_ext_attachment_delivery_failed`) over a recording
//! send seam. The route reads no database.

#[path = "common/attachment_send.rs"]
mod fakes;

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use fakes::{FakeSend, large_body, slack_rows, slack_sent};
use gobby_comms::attachment_send::http::{
    ATTACHMENT_PATH, AttachmentRoute, BAD_FILENAME, DELIVERY_FAILED, TEMP_DIR_PREFIX,
    attachment_router, bare_filename,
};
use gobby_comms::attachment_send::{
    ATTACHMENT_CAP_KEY, AttachmentOutcome, AttachmentSend, MANAGER_UNAVAILABLE, SendError,
};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::grant::{DirectConnections, managed_direct_grant};
use gobby_core::mcp::LauncherScope;
use serde_json::{Value, json};
use tower_service::Service;

const SUCCESS: &str = include_str!("../../../tests/contracts/v3/comms_attachment.json");
const BAD_FILENAME_CASE: &str =
    include_str!("../../../tests/contracts/v3/comms_ext_attachment_bad_filename.json");
const OVERSIZE: &str =
    include_str!("../../../tests/contracts/v3/comms_ext_attachment_oversize.json");
const DELIVERY_FAILED_CASE: &str =
    include_str!("../../../tests/contracts/v3/comms_ext_attachment_delivery_failed.json");

const MIB: usize = 1024 * 1024;

struct Reply {
    status: StatusCode,
    body: Value,
}

fn operator() -> Caller {
    Caller::ApiKey {
        user_id: "21000000-0000-4000-8000-000000000001".into(),
        machine_id: "21000000-0000-4000-8000-000000000002".into(),
        key_id: "synthetic-key".into(),
    }
}

fn claims() -> AgentClaims {
    AgentClaims {
        kind: "session".into(),
        session_id: "5e55e55e-0000-4000-8000-000000000001".into(),
        project_id: "7c1d2e3f-0000-4000-8000-0000000000c3".into(),
        machine_id: "21000000-0000-4000-8000-000000000002".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

fn configured(cap: u64) -> ConfigEpoch {
    let mut values = serde_json::Map::new();
    values.insert(ATTACHMENT_CAP_KEY.to_owned(), json!(cap));
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    }
}

fn route(send: Option<&Arc<FakeSend>>, epoch: ConfigEpoch) -> Router {
    let (_publisher, config) = config_channel(epoch);
    let send = send.map(|send| Arc::clone(send) as Arc<dyn AttachmentSend>);
    attachment_router::<()>(AttachmentRoute::new(send, config))
}

async fn post(router: &Router, admission: Admission, body: &Value) -> Result<Reply> {
    post_body(router, admission, Body::from(body.to_string())).await
}

async fn post_body(router: &Router, admission: Admission, body: Body) -> Result<Reply> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(ATTACHMENT_PATH)
        .header("content-type", "application/json")
        .body(body)?;
    request.extensions_mut().insert(admission);
    let response = router.clone().as_service().call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(Reply { status, body })
}

async fn post_as_operator(router: &Router, body: &Value) -> Result<Reply> {
    post(router, Admission::Admitted(operator()), body).await
}

fn case(recorded: &str) -> Result<Value> {
    Ok(serde_json::from_str(recorded)?)
}

/// A valid body: the recorded success's.
fn body() -> Result<Value> {
    Ok(case(SUCCESS)?["request"]["body"].clone())
}

/// With no send owner bound, Python's no-manager answer.
#[tokio::test]
async fn no_send_owner_answers_503() -> Result<()> {
    let router = route(None, ConfigEpoch::unpublished());
    let reply = post_as_operator(&router, &body()?).await?;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.body, json!({"detail": MANAGER_UNAVAILABLE}));
    assert_eq!(MANAGER_UNAVAILABLE, "Communications manager not available");
    Ok(())
}

/// The owner reporting no manager answers the same 503.
#[tokio::test]
async fn an_unavailable_owner_answers_503() -> Result<()> {
    let send = Arc::new(FakeSend::answering(Err(SendError::Unavailable)));
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let reply = post_as_operator(&router, &body()?).await?;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.body, json!({"detail": MANAGER_UNAVAILABLE}));
    Ok(())
}

/// FastAPI validates the body before the handler runs, so a missing field answers 422 even
/// with no send owner.
#[tokio::test]
async fn a_missing_field_answers_422_before_the_owner_check() -> Result<()> {
    let router = route(None, ConfigEpoch::unpublished());
    let reply = post_as_operator(
        &router,
        &json!({"channel_name": "corpus-slack", "filename": "corpus-errors.txt"}),
    )
    .await?;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body["detail"].is_array(), "{}", reply.body);
    Ok(())
}

/// The recorded traversal name answers 400 and nothing is sent.
#[tokio::test]
async fn recorded_bad_filename_answers_400() -> Result<()> {
    let recorded = case(BAD_FILENAME_CASE)?;
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let reply = post_as_operator(&router, &recorded["request"]["body"]).await?;
    assert_eq!(reply.status.as_u16(), recorded["response"]["status"]);
    assert_eq!(reply.body, recorded["response"]["body"]);
    assert_eq!(reply.body, json!({"detail": BAD_FILENAME}));
    assert!(send.seen().is_empty());
    Ok(())
}

/// Python's `[A-Za-z0-9_-][A-Za-z0-9._-]{0,59}\.(txt|log)`, matched whole.
#[test]
fn bare_filenames_match_python() {
    let base60 = "a".repeat(60);
    let base61 = "a".repeat(61);
    let accepted = [
        "corpus-errors.txt".to_owned(),
        "a.log".to_owned(),
        "_x.txt".to_owned(),
        "-x.txt".to_owned(),
        "x..txt".to_owned(),
        "errors.new.log".to_owned(),
        format!("{base60}.txt"),
    ];
    let refused = [
        "../corpus-errors.txt".to_owned(),
        ".hidden.txt".to_owned(),
        ".txt".to_owned(),
        "x.md".to_owned(),
        "x.TXT".to_owned(),
        "a/b.txt".to_owned(),
        "x.txt\n".to_owned(),
        "\u{e9}.txt".to_owned(),
        "x .txt".to_owned(),
        String::new(),
        format!("{base61}.txt"),
    ];
    for name in &accepted {
        assert!(bare_filename(name), "{name:?} is bare");
    }
    for name in &refused {
        assert!(!bare_filename(name), "{name:?} is not bare");
    }
}

/// The recorded 65,537-byte body answers 413 naming the contract default, and exactly 65,536
/// bytes passes (`len > cap`).
#[tokio::test]
async fn recorded_oversize_answers_413_at_the_default_cap() -> Result<()> {
    let recorded = case(OVERSIZE)?;
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let mut request = recorded["request"]["body"].clone();
    request["content"] = json!(large_body(65_537));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status.as_u16(), recorded["response"]["status"]);
    assert_eq!(reply.body, recorded["response"]["body"]);
    assert!(send.seen().is_empty());

    request["content"] = json!(large_body(65_536));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(send.seen().len(), 1);
    Ok(())
}

/// The configured cap is enforced and named, measured in UTF-8 bytes.
#[tokio::test]
async fn the_configured_cap_is_enforced_in_utf8_bytes() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), configured(100));
    let mut request = body()?;
    request["content"] = json!("x".repeat(101));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.body, json!({"detail": "content exceeds 100 bytes"}));
    // 51 characters, 102 bytes.
    request["content"] = json!("\u{e9}".repeat(51));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(send.seen().is_empty());
    request["content"] = json!("x".repeat(100));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    Ok(())
}

/// The bytes read follow the configured cap: content past 16 MiB sends when the cap allows it,
/// and content over that cap answers Python's 413.
#[tokio::test]
async fn a_larger_configured_cap_admits_a_body_past_sixteen_mib() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), configured(32 * MIB as u64));
    let mut request = body()?;
    request["content"] = json!(large_body(17 * MIB));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    let seen = send.only().context("exactly one send")?;
    assert_eq!(seen.bytes.as_ref().map(Vec::len), Some(17 * MIB));

    request["content"] = json!(large_body(32 * MIB + 1));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        reply.body,
        json!({"detail": "content exceeds 33554432 bytes"})
    );
    assert_eq!(send.seen().len(), 1);
    Ok(())
}

/// Content of exactly the cap passes when every byte of it takes six in JSON (`\u0001`).
#[tokio::test]
async fn fully_escaped_content_at_the_cap_passes() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), configured(MIB as u64));
    let mut request = body()?;
    request["content"] = json!("\u{1}".repeat(MIB));
    assert!(request.to_string().len() > 6 * MIB);
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    let seen = send.only().context("exactly one send")?;
    assert_eq!(seen.bytes.as_ref().map(Vec::len), Some(MIB));
    Ok(())
}

/// A body over six times the cap plus 1 MiB answers the content 413 without being parsed. For
/// oversized content that is Python's answer. The other rows are the named divergence
/// COORD-26923-N3: Python reads the whole body, so it sends small content under a large
/// caption, and answers 400 for the bad filename.
#[tokio::test]
async fn a_body_over_the_read_limit_answers_413() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let mut content = body()?;
    content["content"] = json!(large_body(17 * MIB));
    let mut caption = body()?;
    caption["caption"] = json!(large_body(2 * MIB));
    let mut filename = caption.clone();
    filename["filename"] = json!("../escape.txt");
    for (name, request) in [
        ("content", content),
        ("caption", caption),
        ("filename", filename),
    ] {
        let reply = post_as_operator(&router, &request).await?;
        assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{name}");
        assert_eq!(
            reply.body,
            json!({"detail": "content exceeds 65536 bytes"}),
            "{name}"
        );
    }
    assert!(send.seen().is_empty());
    Ok(())
}

/// The read limit is exact: a body of six times the cap plus 1 MiB sends, and one byte more
/// answers 413.
#[tokio::test]
async fn the_read_limit_is_six_caps_and_one_mib() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), configured(16));
    let mut request = body()?;
    request["content"] = json!("x");
    request["caption"] = json!("");
    let room = 6 * 16 + MIB - request.to_string().len();
    request["caption"] = json!("c".repeat(room));
    assert_eq!(request.to_string().len(), 6 * 16 + MIB);
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    request["caption"] = json!("c".repeat(room + 1));
    let reply = post_as_operator(&router, &request).await?;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.body, json!({"detail": "content exceeds 16 bytes"}));
    assert_eq!(send.seen().len(), 1);
    Ok(())
}

/// A request body whose read fails.
struct BrokenBody;

impl http_body::Body for BrokenBody {
    type Data = axum::body::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Ready(Some(Err(std::io::Error::other("synthetic read failure"))))
    }
}

/// A failed body read is the 400, never the 413, and names nothing.
#[tokio::test]
async fn a_failed_body_read_answers_400() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let admission = Admission::Admitted(operator());
    let reply = post_body(&router, admission, Body::new(BrokenBody)).await?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        json!({"detail": "There was an error parsing the body"})
    );
    assert!(send.seen().is_empty());
    Ok(())
}

/// The recorded success: 200 with the full rows, the content written under a private
/// `gobby-comms-*` temp dir as the bare filename, sent as `text/plain` with the caption and no
/// session or metadata, and the temp dir gone after the answer.
#[tokio::test]
async fn recorded_success_answers_the_full_rows() -> Result<()> {
    let recorded = case(SUCCESS)?;
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let request = &recorded["request"]["body"];
    let reply = post_as_operator(&router, request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, recorded["response"]["body"]);

    let seen = send.only().context("exactly one send")?;
    assert_eq!(seen.request.channel_name, "corpus-slack");
    assert_eq!(seen.request.filename.as_deref(), Some("corpus-errors.txt"));
    assert_eq!(seen.request.content_type, "text/plain");
    assert_eq!(seen.request.caption, "corpus caption");
    assert_eq!(seen.request.session_id, None);
    assert_eq!(seen.request.metadata, None);
    assert_eq!(
        seen.bytes.as_deref(),
        Some(&b"corpus attachment line one\n"[..])
    );
    let file = seen.file();
    assert_eq!(
        file.file_name().and_then(|name| name.to_str()),
        Some("corpus-errors.txt")
    );
    let dir = file.parent().context("the temp dir")?;
    assert!(
        dir.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(TEMP_DIR_PREFIX)),
        "{}",
        dir.display()
    );
    if cfg!(unix) {
        assert_eq!(seen.dir_mode, Some(0o700));
        assert_eq!(seen.file_mode.map(|mode| mode & 0o077), Some(0));
    }
    assert!(!dir.exists(), "the temp dir is removed");
    assert_eq!(TEMP_DIR_PREFIX, "gobby-comms-");
    Ok(())
}

/// An omitted caption sends as Python's default, the empty text.
#[tokio::test]
async fn an_omitted_caption_sends_empty() -> Result<()> {
    let send = Arc::new(FakeSend::sent());
    let router = route(Some(&send), ConfigEpoch::unpublished());
    let reply = post_as_operator(
        &router,
        &json!({"channel_name": "corpus-slack", "filename": "a.log", "content": "x"}),
    )
    .await?;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        send.only().map(|seen| seen.request.caption),
        Some(String::new())
    );
    Ok(())
}

/// `ChannelNotFoundError` answers 404 with its text; another `ValueError` 400 with its text;
/// another exception, and an unknown outcome, 500.
#[tokio::test]
async fn manager_refusals_map_to_python_statuses() -> Result<()> {
    let cases = [
        (
            Err(SendError::Raised("synthetic failure".into())),
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
        ),
        // D3: an outcome the owner could not learn answers the global 500, never 502.
        (
            Err(SendError::Unknown),
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
        ),
        (
            Ok(AttachmentOutcome::NotFound(
                "Channel 'corpus-missing' not found or not active".into(),
            )),
            StatusCode::NOT_FOUND,
            Some(json!({"detail": "Channel 'corpus-missing' not found or not active"})),
        ),
        (
            Ok(AttachmentOutcome::Invalid {
                error: "File size 99 exceeds slack limit of 9 bytes".into(),
                error_type: "ValueError".into(),
            }),
            StatusCode::BAD_REQUEST,
            Some(json!({"detail": "File size 99 exceeds slack limit of 9 bytes"})),
        ),
    ];
    for (outcome, status, detail) in cases {
        let send = Arc::new(FakeSend::answering(outcome.clone()));
        let router = route(Some(&send), ConfigEpoch::unpublished());
        let reply = post_as_operator(&router, &body()?).await?;
        assert_eq!(reply.status, status, "{outcome:?}");
        if let Some(detail) = detail {
            assert_eq!(reply.body, detail, "{outcome:?}");
        }
    }
    Ok(())
}

/// The recorded failed delivery answers 502 with the message's error; a failed message with
/// no error, or an empty one, answers Python's fallback (`message.error or ...`).
#[tokio::test]
async fn failed_delivery_answers_502() -> Result<()> {
    let recorded = case(DELIVERY_FAILED_CASE)?;
    let (mut message, attachment) = slack_rows();
    message.insert("status".into(), json!("failed"));
    let recorded_error = recorded["response"]["body"]["detail"]
        .as_str()
        .context("the recorded detail")?
        .to_owned();
    for (error, detail) in [
        (Some(recorded_error.clone()), recorded_error.clone()),
        (None, DELIVERY_FAILED.to_owned()),
        (Some(String::new()), DELIVERY_FAILED.to_owned()),
    ] {
        let send = Arc::new(FakeSend::answering(Ok(AttachmentOutcome::Failed {
            message: message.clone(),
            attachment: attachment.clone(),
            error: error.clone(),
        })));
        let router = route(Some(&send), ConfigEpoch::unpublished());
        let reply = post_as_operator(&router, &recorded["request"]["body"]).await?;
        assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{error:?}");
        assert_eq!(reply.body, json!({"detail": detail}), "{error:?}");
    }
    assert_eq!(DELIVERY_FAILED, "Attachment delivery failed");
    Ok(())
}

/// Whatever the send answers, the temp dir is gone once the route has answered.
#[tokio::test]
async fn the_temp_dir_is_removed_on_every_path() -> Result<()> {
    let (message, attachment) = slack_rows();
    let outcomes = [
        Ok(slack_sent()),
        Ok(AttachmentOutcome::Failed {
            message,
            attachment,
            error: Some("synthetic".into()),
        }),
        Ok(AttachmentOutcome::NotFound("synthetic".into())),
        Ok(AttachmentOutcome::Invalid {
            error: "synthetic".into(),
            error_type: "ValueError".into(),
        }),
        Err(SendError::Raised("synthetic".into())),
        Err(SendError::Unavailable),
        Err(SendError::Unknown),
    ];
    for outcome in outcomes {
        let send = Arc::new(FakeSend::answering(outcome.clone()));
        let router = route(Some(&send), ConfigEpoch::unpublished());
        post_as_operator(&router, &body()?).await?;
        assert_eq!(send.seen().len(), 1, "{outcome:?}");
        let seen = send
            .only()
            .with_context(|| format!("one send for {outcome:?}"))?;
        assert_eq!(
            seen.bytes.as_deref(),
            Some(&b"corpus attachment line one\n"[..]),
            "{outcome:?}"
        );
        let dir = seen.file().parent().context("the temp dir")?.to_path_buf();
        assert!(!dir.exists(), "{outcome:?} left {}", dir.display());
    }
    Ok(())
}

/// The message list's admission: an operator key, break-glass or a browser session is
/// admitted; an agent bearer, renewing or not, answers 401 `route_not_permitted`, whatever its
/// body (valid, a bad filename, or missing a field); a runtime grant, a confined browser,
/// in-process and daemon-owned work answer 403 (`crates/gcomms/src/http.rs:83-92`); no
/// credential answers 401. Admission comes before the body is read.
#[tokio::test]
async fn admission_matches_the_message_list() -> Result<()> {
    let router = route(None, ConfigEpoch::unpublished());
    let valid = body()?;
    for admitted in [
        operator(),
        Caller::BreakGlass,
        Caller::Browser {
            user_id: "21000000-0000-4000-8000-000000000001".into(),
        },
    ] {
        let reply = post(&router, Admission::Admitted(admitted.clone()), &valid).await?;
        assert_eq!(
            reply.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{admitted:?}"
        );
    }
    let invalid = json!({"channel_name": "corpus-slack", "filename": "../x.txt", "content": "x"});
    // A body FastAPI would refuse with 422: an agent is still refused first.
    let incomplete = json!({"channel_name": "corpus-slack", "filename": "corpus-errors.txt"});
    for agent in [Caller::Agent(claims()), Caller::AgentRenewal(claims())] {
        for body in [&valid, &invalid, &incomplete] {
            let reply = post(&router, Admission::Admitted(agent.clone()), body).await?;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{agent:?}");
            assert_eq!(reply.body["code"], "route_not_permitted", "{agent:?}");
        }
    }
    let grant = managed_direct_grant(
        "7c1d2e3f-0000-4000-8000-0000000000c3",
        "21000000-0000-4000-8000-000000000002",
        &DirectConnections::postgres("postgresql://fixture@127.0.0.1:1/fixture"),
    );
    for refused in [
        Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
            principal: grant.principal.clone(),
            grant: grant.clone(),
            bearer: GrantBearer::BreakGlass,
        })),
        Caller::BrowserConfined(Confinement {
            user_id: "21000000-0000-4000-8000-000000000001".into(),
            project_id: "7c1d2e3f-0000-4000-8000-0000000000c3".into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        }),
        Caller::Internal {
            family: "synthetic",
            on_behalf: None,
        },
        Caller::DaemonOwned {
            pipeline_execution_id: None,
            launcher: LauncherScope::unbound(),
        },
    ] {
        let reply = post(&router, Admission::Admitted(refused.clone()), &valid).await?;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{refused:?}");
    }
    let reply = post(&router, Admission::Unauthenticated, &valid).await?;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.body["code"], "missing_auth");
    Ok(())
}
