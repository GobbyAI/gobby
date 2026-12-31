//! Asks a daemon about its own state, and tells an absent daemon from one that did not answer.
//!
//! `OperatorClient::request` gives one error for every transport failure and drops the body of a
//! gateway failure. A verb that starts or stops the daemon needs both, without a second request
//! that could see another state.

use std::error::Error;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::Value;
use tokio::net::{lookup_host, TcpStream, UdpSocket};
use tokio::time::{timeout, Instant};

use super::{unanswered, LocalListenerError, OperatorClient};
use crate::command::CommandError;

/// A longer body of a success is dropped. A daemon's account of itself is far shorter.
const MAX_BODY: usize = 1024 * 1024;

/// What one GET found.
#[derive(Debug)]
pub enum Probe {
    /// Every address of the configured host belongs to this machine and refused the connection, so
    /// no daemon listens there. A daemon can still run at another address, and one can start next.
    Refused,
    /// No complete answer: a timeout, a dropped connection or an unusable request. A daemon may
    /// be running.
    Unanswered(CommandError),
    /// A complete answer of any status. The raw text is not kept, because a gateway failure can
    /// hold backend output: decode the fields that you know, and print no others.
    Answered {
        status: StatusCode,
        /// `None` when the body is not JSON or is too long.
        body: Option<Value>,
    },
}

impl OperatorClient {
    /// Sends one GET, whose connection and answer together take at most `deadline`.
    pub async fn probe(&self, path: &[&str], deadline: Duration) -> Probe {
        let started = Instant::now();
        match self.verify_local_listener().await {
            Ok(()) => {}
            Err(LocalListenerError::Refused) => return Probe::Refused,
            Err(error) => return Probe::Unanswered(error.into()),
        }
        let request = match self.request_builder(Method::GET, path, &[], None, None, deadline) {
            Ok(request) => request,
            Err(error) => return Probe::Unanswered(error),
        };
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                let left = deadline.saturating_sub(started.elapsed());
                let absent =
                    refused(&error) && timeout(left, self.is_absent()).await.unwrap_or(false);
                return if absent {
                    Probe::Refused
                } else {
                    Probe::Unanswered(unanswered(&error))
                };
            }
        };
        let status = response.status();
        match Self::read_body(response, MAX_BODY).await {
            Ok(bytes) => Probe::Answered {
                status,
                body: serde_json::from_slice(&bytes).ok(),
            },
            Err(error) => Probe::Unanswered(error),
        }
    }

    /// Whether every address of the daemon's host is this machine's and refuses. The HTTP client
    /// reports only the last address that it tried, so another one may have hung.
    async fn is_absent(&self) -> bool {
        let (Some(host), Some(port)) = (
            self.base_url.host_str(),
            self.base_url.port_or_known_default(),
        ) else {
            return false;
        };
        let host = host.trim_matches(['[', ']']);
        match lookup_host((host, port)).await {
            Ok(addresses) => every_address_refuses(&addresses.collect::<Vec<_>>()).await,
            Err(_) => false,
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

/// Whether nothing listens at any of `addresses`, all of which this machine must own.
async fn every_address_refuses(addresses: &[SocketAddr]) -> bool {
    for address in addresses {
        // Only an address of this machine can be bound.
        if UdpSocket::bind((address.ip(), 0)).await.is_err() {
            return false;
        }
        match TcpStream::connect(address).await {
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {}
            _ => return false,
        }
    }
    !addresses.is_empty()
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

    #[tokio::test]
    async fn a_success_keeps_only_a_bounded_body() {
        for (length, kept) in [(MAX_BODY, true), (MAX_BODY + 1, false)] {
            // JSON of exactly `length` bytes.
            let json = format!("\"{}\"", "x".repeat(length - 2));
            let response = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n{json}");
            let Probe::Answered { status, body } = answered_with(response).await else {
                panic!("no answer");
            };
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.is_some(), kept, "{length} bytes");
        }
    }

    #[tokio::test]
    async fn one_address_that_does_not_refuse_leaves_the_daemon_unknown() {
        let (listener, _) = listener().await;
        let listening = listener.local_addr().expect("address");
        let closed = {
            let gone = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            gone.local_addr().expect("address")
        };
        // Reserved for documentation, so no machine owns it.
        let foreign = SocketAddr::from(([192, 0, 2, 1], closed.port()));

        assert!(every_address_refuses(&[closed]).await);
        assert!(!every_address_refuses(&[]).await);
        assert!(!every_address_refuses(&[closed, listening]).await);
        assert!(!every_address_refuses(&[foreign]).await);
        assert!(!every_address_refuses(&[closed, foreign]).await);
    }
}
