use axum::http::HeaderValue;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};

use super::*;

impl Call<'_> {
    pub(in crate::mcp) fn is_native_transport(&self) -> bool {
        self.native_ticket.is_some()
    }

    pub(in crate::mcp) async fn ticket(&self) -> Option<Ticket> {
        if let Some(ticket) = &self.native_ticket {
            self.table.check(ticket).ok()?;
            return Some(ticket.clone());
        }
        match self.table.probe(self.parts, self.session).await {
            ProbeOutcome::Proceed(ticket) => Some(ticket),
            _ => None,
        }
    }
}

pub(in crate::mcp) struct TransportCall {
    cancel: Arc<Registry>,
    metrics_pool: Option<Arc<Pool>>,
    status: Option<crate::mcp::status::Status>,
    tools: Arc<NativeTools>,
    table: Arc<SessionTable>,
}

impl TransportCall {
    pub(in crate::mcp) fn new(runtime: &NativeRuntime) -> Option<Self> {
        Some(Self {
            cancel: Arc::clone(runtime.cancel()?),
            metrics_pool: runtime.metrics_pool.clone(),
            status: runtime.status,
            tools: Arc::clone(runtime.tools()?),
            table: Arc::clone(runtime.sessions()?),
        })
    }

    pub(in crate::mcp) async fn serve(
        &self,
        parts: &Parts,
        session: &str,
        ticket: Ticket,
        body: &[u8],
    ) -> Option<Response<Body>> {
        Call {
            cancel: &self.cancel,
            policy: None,
            metrics_pool: self.metrics_pool.as_ref(),
            status: self.status,
            tools: &self.tools,
            table: &self.table,
            parts,
            session,
            native_ticket: Some(ticket),
        }
        .serve(body)
        .await
    }
}

/// The SDK's finite reply with one JSON-RPC result event.
pub(in crate::mcp) fn sse(id: &Value, session: &str, result: Value) -> Response<Body> {
    let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
    sse_body(session, sse_message(message))
}

pub(in crate::mcp) fn sse_message(message: Value) -> Body {
    Body::from(format!("event: message\r\ndata: {message}\r\n\r\n"))
}

pub(in crate::mcp) fn sse_body(session: &str, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Ok(session) = HeaderValue::from_str(session) {
        headers.insert(SESSION_HEADER, session);
    }
    response
}
