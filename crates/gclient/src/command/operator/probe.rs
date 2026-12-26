//! Asks a daemon about its own state, and tells an absent daemon from one that did not answer.
//!
//! `OperatorClient::request` gives one error for every transport failure and drops the body of a
//! gateway failure. A verb that starts or stops the daemon needs both, without a second request
//! that could see another state.

use std::error::Error;
use std::io::ErrorKind;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::Value;

use super::{unanswered, OperatorClient};
use crate::command::CommandError;

/// What one GET found.
#[derive(Debug)]
pub enum Probe {
    /// The operating system refused the connection, so no daemon listens there.
    Refused,
    /// No complete answer: a timeout, a dropped connection or an unusable request. A daemon may
    /// be running.
    Unanswered(CommandError),
    /// A complete answer of any status. The raw text is not kept, because a gateway failure can
    /// hold backend output: decode the fields that you know, and print no others.
    Answered {
        status: StatusCode,
        /// `None` when the body is not JSON or is too long for an error.
        body: Option<Value>,
    },
}

impl OperatorClient {
    /// Sends one GET, whose connection and answer together take at most `deadline`.
    pub async fn probe(&self, path: &[&str], deadline: Duration) -> Probe {
        let response = match self
            .exchange(Method::GET, path, &[], None, None, deadline)
            .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) if refused(&error) => return Probe::Refused,
            Ok(Err(error)) => return Probe::Unanswered(unanswered(&error)),
            Err(error) => return Probe::Unanswered(error),
        };
        let status = response.status();
        match Self::read_body(response).await {
            Ok(bytes) => Probe::Answered {
                status,
                body: serde_json::from_slice(&bytes).ok(),
            },
            Err(error) => Probe::Unanswered(error),
        }
    }
}

fn refused(error: &reqwest::Error) -> bool {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io.kind() == ErrorKind::ConnectionRefused {
                return true;
            }
        }
        source = cause.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const PATH: [&str; 2] = ["api", "health"];

    async fn listener() -> (TcpListener, OperatorClient) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let client = OperatorClient::new(&format!("http://{address}"), None).expect("client");
        (listener, client)
    }

    /// Probes a daemon that answers one request with `response` and closes.
    async fn answered_with(response: String) -> Probe {
        let (listener, client) = listener().await;
        let serve = async {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await.expect("request");
            stream.write_all(response.as_bytes()).await.expect("answer");
        };
        tokio::join!(client.probe(&PATH, Duration::from_secs(5)), serve).0
    }

    fn unavailable(body: &str) -> String {
        format!(
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn only_a_refused_connection_means_no_daemon() {
        let (listener, client) = listener().await;
        // Accepted by the system and never answered.
        let hung = client.probe(&PATH, Duration::from_millis(200)).await;
        assert!(matches!(hung, Probe::Unanswered(_)), "{hung:?}");
        drop(listener);
        let absent = client.probe(&PATH, Duration::from_secs(5)).await;
        assert!(matches!(absent, Probe::Refused), "{absent:?}");

        for response in ["", "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n[]"] {
            let cut = answered_with(response.into()).await;
            assert!(matches!(cut, Probe::Unanswered(_)), "{response:?}: {cut:?}");
        }
    }

    #[tokio::test]
    async fn a_gateway_failure_keeps_its_bounded_json() {
        let Probe::Answered { status, body } =
            answered_with(unavailable(r#"{"state":"starting"}"#)).await
        else {
            panic!("no answer");
        };
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, Some(serde_json::json!({"state": "starting"})));

        for body in [
            "a traceback".to_string(),
            format!("\"{}\"", "x".repeat(20_000)),
        ] {
            let Probe::Answered { body, .. } = answered_with(unavailable(&body)).await else {
                panic!("no answer");
            };
            assert_eq!(body, None);
        }
    }
}
