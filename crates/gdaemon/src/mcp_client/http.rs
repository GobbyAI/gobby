//! The HTTP transports: streamable HTTP through rmcp's worker, and the HTTP client that it and
//! the legacy SSE transport ([`super::sse`]) share.
//!
//! [`Http`] alone holds the spec's URL and headers and the server's session id. rmcp gets
//! neither, and every failure is an [`HttpError`], whose text is fixed, so nothing that rmcp logs
//! can carry a spec value. A redirect is followed only within the configured origin, as Python's
//! MCP client does. Proxies come from the environment variables only, and so do certificates to
//! trust instead of the built-in roots.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt};
use gobby_runtime::probe::tls::trusted;
use http::header::{ACCEPT, CONTENT_TYPE, LOCATION, WWW_AUTHENTICATE};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use reqwest::{Client, Response, Url, redirect};
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, RequestId, ServerJsonRpcMessage};
use rmcp::serve_client;
use rmcp::transport::DynamicTransportError;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    StreamableHttpError, StreamableHttpPostResponse,
};
use sse_stream::{Error as SseError, Sse, SseStream};

use super::sse::LegacySse;
use super::wire::{ServerSpec, Transport};
use super::{ConnectError, Launched, probe};

/// Python's MCP client bounds: a connect, and the silence allowed on an open response.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(300);
/// httpx's limit.
const MAX_REDIRECTS: usize = 20;
/// The largest event or JSON body a server may send, which is rmcp's own event limit.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

const JSON: HeaderValue = HeaderValue::from_static("application/json");
pub(super) const EVENT_STREAM: HeaderValue = HeaderValue::from_static("text/event-stream");
const JSON_OR_EVENT_STREAM: HeaderValue =
    HeaderValue::from_static("application/json, text/event-stream");
const SESSION_ID: HeaderName = HeaderName::from_static("mcp-session-id");
const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");
/// What rmcp is told instead of the URL and the session id, both of which it may log.
const WITHHELD: &str = "withheld";

/// Why an HTTP exchange failed. Its text is fixed: a reqwest error names the URL.
pub(super) enum HttpError {
    /// A 401, with its `WWW-Authenticate` challenge when it has a readable one.
    Unauthorized(Option<String>),
    Failed,
}

impl fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unauthorized(_) => "the server refused the credentials",
            Self::Failed => "the HTTP exchange failed",
        })
    }
}

impl fmt::Debug for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for HttpError {}

impl From<HttpError> for StreamableHttpError<HttpError> {
    fn from(error: HttpError) -> Self {
        Self::Client(error)
    }
}

/// The challenge of a send that failed with a 401, or `None` for any other failure.
pub(super) fn refusal(error: &DynamicTransportError) -> Option<Option<String>> {
    let error = error.error.as_ref();
    let streamable = error.downcast_ref::<StreamableHttpError<HttpError>>();
    let http = match streamable {
        Some(StreamableHttpError::Client(error)) => Some(error),
        _ => error.downcast_ref::<HttpError>(),
    };
    match http {
        Some(HttpError::Unauthorized(challenge)) => Some(challenge.clone()),
        _ => None,
    }
}

/// Connects to `spec`'s HTTP or SSE endpoint and opens its MCP session.
pub(super) async fn launch(spec: &ServerSpec) -> Result<Launched, ConnectError> {
    let http = Http::new(spec).ok_or(ConnectError::Failed)?;
    let refused = Arc::clone(&http.refused);
    let service = match spec.transport {
        Transport::Sse => legacy_sse(http).await,
        _ => streamable(http).await,
    };
    match service {
        Some(service) => Ok(Launched {
            service,
            child: None,
        }),
        // rmcp loses the cause when the handshake's second message is refused, so ask the client.
        None => Err(match refused.get() {
            Some(challenge) => ConnectError::Unauthorized(challenge.clone()),
            None => ConnectError::Failed,
        }),
    }
}

/// The legacy transport is older than the probe, so it always initializes, as in Python.
async fn legacy_sse(http: Http) -> Option<probe::Session> {
    let transport = LegacySse::open(http).await.ok()?;
    serve_client(probe::client(), transport).await.ok()
}

async fn streamable(http: Http) -> Option<probe::Session> {
    // No re-initialize on an expired session: it would send a written request again.
    let config =
        StreamableHttpClientTransportConfig::with_uri(WITHHELD).reinit_on_expired_session(false);
    probe::connect(StreamableHttpClientTransport::with_client(http, config)).await
}

/// One server's HTTP client.
#[derive(Clone)]
pub(super) struct Http {
    client: Client,
    pub(super) url: Url,
    /// The spec's headers, marked sensitive. A protocol header of the same name replaces one.
    headers: HeaderMap,
    /// The session the server opened.
    session: Arc<OnceLock<HeaderValue>>,
    /// The challenge of the first 401.
    refused: Arc<OnceLock<Option<String>>>,
}

impl Http {
    /// `None` when the URL or a header is malformed, or when the certificates that the
    /// environment names cannot be loaded.
    fn new(spec: &ServerSpec) -> Option<Self> {
        let mut headers = HeaderMap::new();
        for (name, value) in &spec.headers {
            let mut value = HeaderValue::from_str(value).ok()?;
            value.set_sensitive(true);
            headers.insert(HeaderName::from_bytes(name.as_bytes()).ok()?, value);
        }
        // The error names the certificate file, so it is dropped.
        let client = trusted(Client::builder())
            .ok()?
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()
            .ok()?;
        Some(Self {
            client,
            url: Url::parse(spec.url.as_deref()?).ok()?,
            headers,
            session: Arc::default(),
            refused: Arc::default(),
        })
    }

    /// Sends one request, following redirects within the origin. A redirect it does not follow
    /// comes back as the response. A 401 is an error.
    pub(super) async fn send(
        &self,
        method: Method,
        url: &Url,
        protocol: HeaderMap,
        body: Bytes,
    ) -> Result<Response, HttpError> {
        if self.headers.contains_key(reqwest::header::AUTHORIZATION) && !same_origin(&self.url, url)
        {
            return Err(HttpError::Failed);
        }
        let mut url = url.clone();
        let mut followed = 0;
        loop {
            let response = self
                .client
                .request(method.clone(), url.clone())
                .headers(self.headers.clone())
                .headers(protocol.clone())
                .body(body.clone())
                .send()
                .await
                .map_err(|_| HttpError::Failed)?;
            if response.status() == StatusCode::UNAUTHORIZED {
                let challenge = response.headers().get(WWW_AUTHENTICATE);
                let challenge = challenge.and_then(|value| value.to_str().ok());
                let challenge = challenge.map(str::to_owned);
                let _ = self.refused.set(challenge.clone());
                return Err(HttpError::Unauthorized(challenge));
            }
            match redirected(&method, &url, &response) {
                Some(next)
                    if followed < MAX_REDIRECTS
                        && (!self.headers.contains_key(reqwest::header::AUTHORIZATION)
                            || same_origin(&self.url, &next)) =>
                {
                    url = next
                }
                _ => return Ok(response),
            }
            followed += 1;
        }
    }

    /// Posts one JSON-RPC message.
    pub(super) async fn post(
        &self,
        url: &Url,
        message: &ClientJsonRpcMessage,
        mut protocol: HeaderMap,
    ) -> Result<Response, HttpError> {
        let body = serde_json::to_vec(message).map_err(|_| HttpError::Failed)?;
        protocol.insert(CONTENT_TYPE, JSON);
        self.send(Method::POST, url, protocol, body.into()).await
    }

    /// Posts the `server/discover` request with id `probe`. Within [`probe::LIMIT`], any response
    /// that is no answer to it counts as a refusal, as in Python's MCP client. A 401, a redirect
    /// that is not followed, a failed send and a JSON body that breaks off are errors, so nothing
    /// is initialized after them.
    async fn discover(
        &self,
        probe: &RequestId,
        message: &ClientJsonRpcMessage,
        protocol: HeaderMap,
    ) -> Result<ServerJsonRpcMessage, HttpError> {
        let exchange = async {
            let response = self.post(&self.url, message, protocol).await?;
            match response.status().is_redirection() {
                true => Err(HttpError::Failed),
                false => discovery(response, probe).await,
            }
        };
        let answer = match tokio::time::timeout(probe::LIMIT, exchange).await {
            Ok(answer) => answer?,
            Err(_) => None,
        };
        Ok(answer.unwrap_or_else(|| probe::refused(probe.clone())))
    }

    /// The protocol's headers for one streamable HTTP request.
    fn protocol(
        &self,
        accept: HeaderValue,
        in_session: bool,
        extra: HashMap<HeaderName, HeaderValue>,
    ) -> HeaderMap {
        let mut headers: HeaderMap = extra.into_iter().collect();
        headers.insert(ACCEPT, accept);
        if let Some(session) = self.session.get().filter(|_| in_session) {
            headers.insert(SESSION_ID, session.clone());
        }
        headers
    }
}

/// Where `response` redirects to, when Python's MCP client would follow it: the method stays the
/// same, the target is within `sent`'s origin, and it brings no userinfo of its own.
fn redirected(method: &Method, sent: &Url, response: &Response) -> Option<Url> {
    let keeps_method = match response.status().as_u16() {
        307 | 308 => true,
        301..=303 => *method == Method::GET,
        _ => false,
    };
    let location = response.headers().get(LOCATION)?.to_str().ok()?;
    let next = sent.join(location).ok().filter(|_| keeps_method)?;
    let own_userinfo = userinfo(&next) != ("", None) && userinfo(&next) != userinfo(sent);
    let upgrade = sent.scheme() == "http"
        && next.scheme() == "https"
        && sent.host() == next.host()
        && sent.port().is_none()
        && next.port().is_none();
    (!own_userinfo && (same_origin(sent, &next) || upgrade)).then_some(next)
}

/// The credentials in `url`, which reqwest would send as a Basic `Authorization` header.
pub(super) fn userinfo(url: &Url) -> (&str, Option<&str>) {
    (url.username(), url.password())
}

pub(super) fn same_origin(left: &Url, right: &Url) -> bool {
    (left.scheme(), left.host(), left.port()) == (right.scheme(), right.host(), right.port())
}

pub(super) fn has_type(response: &Response, kind: &HeaderValue) -> bool {
    let actual = response.headers().get(CONTENT_TYPE);
    actual.is_some_and(|actual| {
        let length = kind.len();
        let prefix = actual.as_bytes().get(..length);
        prefix.is_some_and(|prefix| prefix.eq_ignore_ascii_case(kind.as_bytes()))
    })
}

/// The whole response body. One over [`MAX_MESSAGE_BYTES`] is an error.
async fn read_body(mut response: Response) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| HttpError::Failed)? {
        if body.len() + chunk.len() > MAX_MESSAGE_BYTES {
            return Err(HttpError::Failed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The answer to the request with id `probe` in `response`, which may be an event stream, or
/// `None` when it holds none. An error may not name the request it answers, so it is given `probe`.
/// As in Python, a stream that breaks off holds no answer, and a JSON body that does is an error.
async fn discovery(
    response: Response,
    probe: &RequestId,
) -> Result<Option<ServerJsonRpcMessage>, HttpError> {
    let answers = |message: ServerJsonRpcMessage| match message {
        ServerJsonRpcMessage::Error(refusal) => Some(ServerJsonRpcMessage::error(
            refusal.error,
            Some(probe.clone()),
        )),
        ServerJsonRpcMessage::Response(answer) if answer.id == *probe => {
            Some(ServerJsonRpcMessage::Response(answer))
        }
        _ => None,
    };
    let success = response.status().is_success();
    if success && has_type(&response, &EVENT_STREAM) {
        let mut events = events(response);
        while let Some(Ok(event)) = events.next().await {
            let message = event.data.and_then(|data| serde_json::from_str(&data).ok());
            if let Some(answer) = message.and_then(answers) {
                return Ok(Some(answer));
            }
        }
        return Ok(None);
    }
    if !has_type(&response, &JSON) {
        return Ok(None);
    }
    let body = read_body(response).await?;
    let answer = serde_json::from_slice(&body).ok().and_then(answers);
    Ok(answer.filter(|answer| success || matches!(answer, ServerJsonRpcMessage::Error(_))))
}

/// The response body as server-sent events. It ends with an error at an event over
/// [`MAX_MESSAGE_BYTES`].
pub(super) fn events(response: Response) -> BoxStream<'static, Result<Sse, SseError>> {
    let start = (response, EventSize::default());
    let chunks = stream::try_unfold(start, |(mut response, mut size)| async move {
        match response.chunk().await {
            Ok(Some(chunk)) if size.admits(&chunk) => Ok(Some((chunk, (response, size)))),
            Ok(None) => Ok(None),
            _ => Err(HttpError::Failed),
        }
    });
    SseStream::from_bytes_stream(chunks).boxed()
}

/// The size of the event being read. A blank line ends an event.
#[derive(Default)]
struct EventSize {
    event: usize,
    line: usize,
}

impl EventSize {
    fn admits(&mut self, chunk: &[u8]) -> bool {
        chunk.iter().all(|byte| {
            match byte {
                b'\n' if self.line == 0 => self.event = 0,
                b'\n' => self.line = 0,
                b'\r' => {}
                _ => {
                    self.line += 1;
                    self.event += 1;
                }
            }
            self.event <= MAX_MESSAGE_BYTES
        })
    }
}

impl StreamableHttpClient for Http {
    type Error = HttpError;

    async fn post_message(
        &self,
        _uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<HttpError>> {
        let in_session = session_id.is_some();
        let protocol = self.protocol(JSON_OR_EVENT_STREAM, in_session, custom_headers);
        if let ClientJsonRpcMessage::Request(request) = &message
            && matches!(request.request, ClientRequest::DiscoverRequest(_))
        {
            let answer = self.discover(&request.id, &message, protocol).await?;
            return Ok(StreamableHttpPostResponse::Json(answer, None));
        }
        let response = self.post(&self.url, &message, protocol).await?;
        let status = response.status();
        let ClientJsonRpcMessage::Request(request) = message else {
            // Only a request has an answer to read.
            return match status.is_success() {
                true => Ok(StreamableHttpPostResponse::Accepted),
                false => Err(HttpError::Failed.into()),
            };
        };
        if status == StatusCode::ACCEPTED {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        // Only the handshake opens a session.
        if matches!(request.request, ClientRequest::InitializeRequest(_))
            && let Some(session) = response.headers().get(SESSION_ID)
        {
            let mut session = session.clone();
            session.set_sensitive(true);
            let _ = self.session.set(session);
        }
        let session = self.session.get().map(|_| WITHHELD.to_owned());
        if status.is_success() && has_type(&response, &EVENT_STREAM) {
            return Ok(StreamableHttpPostResponse::Sse(events(response), session));
        }
        if !has_type(&response, &JSON) {
            return Err(HttpError::Failed.into());
        }
        let body = read_body(response).await?;
        let expired = status == StatusCode::NOT_FOUND && in_session;
        match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
            // In a session, a 404 says that the session is gone, often in a JSON-RPC error that
            // names no request. Only one that names this request answers it.
            Ok(ServerJsonRpcMessage::Error(refusal))
                if expired && refusal.id.as_ref() != Some(&request.id) =>
            {
                Err(HttpError::Failed.into())
            }
            // Any other refusal may not name the request it answers, so it is given this one's id.
            Ok(ServerJsonRpcMessage::Error(refusal)) => Ok(StreamableHttpPostResponse::Json(
                ServerJsonRpcMessage::error(refusal.error, Some(request.id)),
                session,
            )),
            Ok(answer) if status.is_success() => {
                Ok(StreamableHttpPostResponse::Json(answer, session))
            }
            _ => Err(HttpError::Failed.into()),
        }
    }

    async fn delete_session(
        &self,
        _uri: Arc<str>,
        _session_id: Arc<str>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<HttpError>> {
        let protocol = self.protocol(JSON_OR_EVENT_STREAM, true, custom_headers);
        let response = self
            .send(Method::DELETE, &self.url, protocol, Bytes::new())
            .await?;
        match response.status() {
            StatusCode::METHOD_NOT_ALLOWED => {
                Err(StreamableHttpError::ServerDoesNotSupportDeleteSession)
            }
            status if status.is_success() => Ok(()),
            _ => Err(HttpError::Failed.into()),
        }
    }

    async fn get_stream(
        &self,
        _uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<HttpError>> {
        let mut protocol = self.protocol(EVENT_STREAM, session_id.is_some(), custom_headers);
        if let Some(last) = last_event_id {
            let last = HeaderValue::from_str(&last).map_err(|_| HttpError::Failed)?;
            protocol.insert(LAST_EVENT_ID, last);
        }
        let response = self
            .send(Method::GET, &self.url, protocol, Bytes::new())
            .await?;
        match response.status() {
            StatusCode::METHOD_NOT_ALLOWED => Err(StreamableHttpError::ServerDoesNotSupportSse),
            status if status.is_success() && has_type(&response, &EVENT_STREAM) => {
                Ok(events(response))
            }
            _ => Err(HttpError::Failed.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use rmcp::model::{ClientJsonRpcMessage, ErrorCode, RequestId, ServerJsonRpcMessage};
    use rmcp::transport::streamable_http_client::{
        StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::super::wire::{ServerSpec, Transport};
    use super::{EventSize, Http, HttpError, MAX_MESSAGE_BYTES, WITHHELD};

    /// Posts the probe, with id 7, to the server behind `listener`.
    async fn probe(
        listener: &TcpListener,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<HttpError>> {
        let address = listener.local_addr().expect("its address");
        let http = Http::new(&ServerSpec {
            id: "probed".to_owned(),
            transport: Transport::Http,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            runtime_hook: None,
            runtime_launch: None,
            url: Some(format!("http://{address}/mcp")),
            headers: BTreeMap::new(),
            connect_timeout_ms: 30_000,
        })
        .expect("a client");
        let discover = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "server/discover",
            "params": {},
        });
        let discover: ClientJsonRpcMessage =
            serde_json::from_value(discover).expect("a discover request");
        http.post_message(WITHHELD.into(), discover, None, None, HashMap::new())
            .await
    }

    /// A server that takes the probe and never answers counts as one that refuses it.
    #[tokio::test(start_paused = true)]
    async fn silence_is_a_refusal_of_the_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");

        let answer = probe(&listener).await;

        let Ok(StreamableHttpPostResponse::Json(ServerJsonRpcMessage::Error(refusal), None)) =
            answer
        else {
            panic!("a refusal in no session");
        };
        assert_eq!(refusal.id, Some(RequestId::Number(7)));
        assert_eq!(refusal.error.code, ErrorCode::METHOD_NOT_FOUND);
    }

    /// A connection lost in the JSON answer to the probe is a transport failure, not a refusal.
    #[tokio::test]
    async fn a_cut_answer_to_the_probe_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let server = async {
            let (mut stream, _) = listener.accept().await.expect("a connection");
            let mut request = [0; 4096];
            let read = stream.read(&mut request).await.expect("a request");
            assert!(read > 0, "the request arrives");
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 99\r\n\r\n{";
            stream.write_all(head.as_bytes()).await.expect("a head");
            stream.shutdown().await.expect("the connection ends");
            // Take the rest of the request, so that closing does not reset the connection.
            while stream.read(&mut request).await.is_ok_and(|read| read > 0) {}
        };

        let (answer, ()) = tokio::join!(probe(&listener), server);

        let failed = matches!(answer, Err(StreamableHttpError::Client(HttpError::Failed)));
        assert!(failed, "the probe fails");
    }

    #[test]
    fn only_one_event_counts_toward_the_size_limit() {
        let half = vec![b'a'; MAX_MESSAGE_BYTES / 2 + 1];
        let mut split = EventSize::default();
        assert!(split.admits(&half) && split.admits(b"\r\n\r\n") && split.admits(&half));
        let mut joined = EventSize::default();
        assert!(joined.admits(&half) && joined.admits(b"\n") && !joined.admits(&half));
    }
}
