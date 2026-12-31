use std::convert::Infallible;
use std::time::Duration;

use axum::http::header::ALLOW;
use axum::response::IntoResponse;
use futures_util::{StreamExt, stream};
use tokio::sync::{mpsc, watch};

use super::*;
use crate::mcp::guards::{self, AnswerBody, Era, Message, SdkAnswer, Verdict};
use crate::mcp::intercept::{TransportCall, sse, sse_body, sse_message};
use crate::websocket::lifetime::Lifetime;

mod handshake;

const KEEPALIVE: Duration = Duration::from_secs(15);
const ENVELOPE_ERROR: &str = "params._meta must be an object carrying the required 'io.modelcontextprotocol/protocolVersion' and 'io.modelcontextprotocol/clientCapabilities' envelope keys";

pub(super) fn selected(state: &FrontDoorState, request: &Request<Body>) -> bool {
    request_path::of(request) == MCP_PATH
        && state.context.extension::<McpTransport>().as_deref() == Some(&McpTransport::Native)
}

pub(super) async fn serve(
    state: &FrontDoorState,
    runtime: Option<&NativeRuntime>,
    request: Request<Body>,
) -> Response<Body> {
    if let Some(Admission::Rejected(refusal)) = request.extensions().get() {
        return refusal.clone().into_response();
    }
    let Some((runtime, table)) = runtime.and_then(|runtime| Some((runtime, runtime.sessions()?)))
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let owner = OwnerKey::of(request.extensions());
    let lifetime = if matches!(*request.method(), Method::GET | Method::POST) {
        state.native_ws.http_lifetime(state, &request)
    } else {
        None
    };
    let (parts, body) = request.into_parts();
    let bytes = if parts.method == Method::POST {
        match read_capped(body).await {
            Read::Whole { bytes, .. } => bytes,
            Read::TooLarge => return too_large(),
            Read::Broken(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    } else {
        Bytes::new()
    };
    let verdict = guards::legacy(runtime.host_policy(), &parts.method, &parts.headers, &bytes);
    let accepted = match verdict {
        Verdict::Answer(answer) if answer.status != 202 => {
            return sdk_answer(answer, &Value::Null);
        }
        Verdict::Answer(answer) => Some(answer),
        Verdict::Pass => None,
    };
    let message = if parts.method == Method::POST {
        match guards::message(&bytes) {
            Ok(message) => Some(message),
            Err(answer) => return sdk_answer(answer, &Value::Null),
        }
    } else {
        None
    };
    let session = session_id(&parts.headers);
    if parts.headers.contains_key(SESSION_HEADER) && session.is_none() {
        return session_not_found();
    }
    let Some(owner) = owner else {
        return session_not_found();
    };
    let entry = match session {
        Some(session) if parts.method == Method::DELETE => {
            return if table.delete_native(session, &owner).is_some() {
                with_session(json_answer(StatusCode::OK, String::new()), session)
            } else {
                session_not_found()
            };
        }
        Some(session) => match table.native_session(session, &owner) {
            Some(entry) => Some(entry),
            None => return session_not_found(),
        },
        None => None,
    };
    if let Some(answer) = accepted {
        return with_session(
            sdk_answer(answer, &Value::Null),
            session.unwrap_or_default(),
        );
    }
    let Some(lifetime) = lifetime else {
        return session_not_found();
    };
    let Some(Message::Request { id, method }) = message else {
        return match session.zip(entry) {
            Some((session, entry)) => sse_body(session, heartbeats(lifetime, entry.closed)),
            None => session_not_found(),
        };
    };
    if guards::era(&parts.headers) == Era::Envelope {
        return rpc_error(StatusCode::BAD_REQUEST, &id, -32602, ENVELOPE_ERROR);
    }
    if method == "initialize" {
        let init = match handshake::initialize(&bytes) {
            Some(init) => init,
            None => return rpc_error(StatusCode::BAD_REQUEST, &id, -32602, "Invalid params"),
        };
        return match session
            .map(str::to_owned)
            .or_else(|| table.open_native(owner))
        {
            Some(session) => sse(&id, &session, init),
            None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    let Some((session, entry)) = session.zip(entry) else {
        return session_not_found();
    };
    let session = session.to_owned();
    let call = TransportCall::new(runtime);
    let reply = {
        let session = session.clone();
        async move {
            match method.as_str() {
                "ping" => sse(&id, &session, json!({})).into_body(),
                "tools/list" => sse(&id, &session, handshake::tools()).into_body(),
                "tools/call" => {
                    // Keep the dispatch future out of the credential and response stream state.
                    if let Some(call) = call
                        && let Some(reply) =
                            Box::pin(call.serve(&parts, &session, entry.ticket, &bytes)).await
                    {
                        return reply.into_body();
                    }
                    error_event(&id, -32602, "Tool is unavailable")
                }
                _ => error_event(&id, -32601, "Method not found"),
            }
        }
    };
    let body = stream::once(async move {
        let mut closed = entry.closed;
        tokio::select! {
            biased;
            _ = closed.changed() => Body::empty(),
            reply = lifetime.proven(reply) => {
                if closed.has_changed().is_err() {
                    Body::empty()
                } else {
                    reply.unwrap_or_else(Body::empty)
                }
            }
        }
    })
    .flat_map(Body::into_data_stream);
    sse_body(&session, Body::from_stream(body))
}

fn heartbeats(lifetime: Lifetime, closed: watch::Receiver<()>) -> Body {
    let (send, receive) = mpsc::channel::<Bytes>(1);
    let produce = Box::pin(lifetime.proven(async move {
        loop {
            tokio::time::sleep(KEEPALIVE).await;
            if send
                .send(Bytes::from_static(b": keepalive\r\n\r\n"))
                .await
                .is_err()
            {
                return;
            }
        }
    }));
    Body::from_stream(stream::unfold(
        (produce, receive, closed),
        |(mut produce, mut receive, mut closed)| async move {
            let event = tokio::select! {
                biased;
                _ = closed.changed() => None,
                _ = &mut produce => None,
                event = receive.recv() => event,
            }?;
            Some((Ok::<_, Infallible>(event), (produce, receive, closed)))
        },
    ))
}

fn with_session(mut response: Response<Body>, session: &str) -> Response<Body> {
    if let Ok(value) = HeaderValue::from_str(session) {
        response.headers_mut().insert(SESSION_HEADER, value);
    }
    response
}

fn sdk_answer(answer: SdkAnswer, id: &Value) -> Response<Body> {
    let mut response = match answer.body {
        AnswerBody::Empty => Response::new(Body::empty()),
        AnswerBody::Text(text) => Response::new(Body::from(text)),
        AnswerBody::Rpc { code, message } => {
            Response::new(Body::from(error(id, code, &message).to_string()))
        }
    };
    *response.status_mut() =
        StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Some(value) = answer.content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(value));
    }
    if let Some(value) = answer.allow {
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static(value));
    }
    response
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn rpc_error(status: StatusCode, id: &Value, code: i64, message: &str) -> Response<Body> {
    json_answer(status, error(id, code, message).to_string())
}

fn error_event(id: &Value, code: i64, message: &str) -> Body {
    sse_message(error(id, code, message))
}
