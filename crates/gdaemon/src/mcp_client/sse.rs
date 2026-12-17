//! The legacy SSE transport, which rmcp does not have: one long-lived event stream brings every
//! server message, and each client message is posted to the endpoint that the stream names first.

use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt};
use http::header::ACCEPT;
use http::{HeaderMap, Method};
use reqwest::Url;
use rmcp::RoleClient;
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::transport::Transport;
use sse_stream::{Error as SseError, Sse};

use super::http::{EVENT_STREAM, Http, HttpError, events, has_type, same_origin, userinfo};

pub(super) struct LegacySse {
    http: Http,
    endpoint: Url,
    events: BoxStream<'static, Result<Sse, SseError>>,
}

impl LegacySse {
    /// Opens the stream and waits for the message endpoint. One on another origin, or with
    /// credentials that are not the configured URL's, is refused as Python refuses it,
    /// because every message carries the spec's headers.
    pub(super) async fn open(http: Http) -> Result<Self, HttpError> {
        let accept = HeaderMap::from_iter([(ACCEPT, EVENT_STREAM)]);
        let response = http
            .send(Method::GET, &http.url, accept, Bytes::new())
            .await?;
        if !response.status().is_success() || !has_type(&response, &EVENT_STREAM) {
            return Err(HttpError::Failed);
        }
        let mut events = events(response);
        let advertised = loop {
            match events.next().await {
                Some(Ok(event)) if event.event.as_deref() == Some("endpoint") => break event.data,
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Err(HttpError::Failed),
            }
        };
        let endpoint = advertised.and_then(|endpoint| http.url.join(&endpoint).ok());
        let endpoint = endpoint.filter(|endpoint| {
            same_origin(&http.url, endpoint) && userinfo(&http.url) == userinfo(endpoint)
        });
        Ok(Self {
            endpoint: endpoint.ok_or(HttpError::Failed)?,
            http,
            events,
        })
    }
}

impl Transport<RoleClient> for LegacySse {
    type Error = HttpError;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), HttpError>> + Send + 'static {
        let http = self.http.clone();
        let endpoint = self.endpoint.clone();
        async move {
            let response = http.post(&endpoint, &message, HeaderMap::new()).await?;
            match response.status().is_success() {
                true => Ok(()),
                false => Err(HttpError::Failed),
            }
        }
    }

    /// The next message, or `None` once the stream ends, which closes the connection. Other
    /// events, and data that is not a message, are skipped.
    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        loop {
            let event = self.events.next().await?.ok()?;
            if event.event.as_deref().is_none_or(|kind| kind == "message")
                && let Some(data) = event.data
                && let Ok(message) = serde_json::from_str(&data)
            {
                return Some(message);
            }
        }
    }

    async fn close(&mut self) -> Result<(), HttpError> {
        self.events = stream::empty().boxed();
        Ok(())
    }
}
