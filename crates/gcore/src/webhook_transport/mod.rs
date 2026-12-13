//! Outbound webhook delivery, ported from Python `gobby.utils.webhook_transport`.
//!
//! A request is validated (method, headers, limits, URL), its host resolved under the total
//! deadline, and every answer checked before any connection. Each attempt then tries the
//! checked addresses in answer order, one pinned client per address, and moves on only when
//! connecting failed. A hostname stays in the URL, so TLS SNI and certificate verification
//! against the webpki roots use it; the Host header is rendered from the validated URL.
//! Redirects are never followed, environment proxies never consulted, and the client neither
//! reuses connections nor retries on its own.

mod address;
mod decode;
mod validate;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use decode::{DecodeError, Decoder};
use reqwest::header::{HOST, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Client, RequestBuilder, Response, retry};
use tokio::time::{Instant, sleep, timeout_at};

use validate::Target;

pub type Resolution<'a> = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>;

/// Looks up a webhook host; tests substitute a fixed answer.
pub trait Resolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> Resolution<'a>;
}

pub struct WebhookTransport<'a> {
    pub resolver: &'a dyn Resolver,
}

pub struct WebhookRequest<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    pub allow_private_addresses: bool,
    pub max_response_bytes: usize,
    pub max_attempts: usize,
    /// Bound on one attempt, from connect through the whole response body.
    pub attempt_timeout: Duration,
    /// Bound on the lookup, every attempt and every retry delay together.
    pub total_timeout: Duration,
    /// Base backoff, doubled per retry and capped at [`MAX_RETRY_DELAY`].
    pub retry_delay: Duration,
}

/// The final response, whatever its status, once retries are spent or not warranted.
#[derive(Debug, PartialEq, Eq)]
pub struct WebhookResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WebhookError {
    /// The HTTP client could not be built.
    #[error("webhook transport unavailable")]
    Unavailable,
    #[error("webhook target address refused")]
    AddressRefused,
    #[error("webhook method refused")]
    MethodRefused,
    #[error("webhook header refused")]
    HeaderRefused,
    #[error("webhook response too large")]
    ResponseTooLarge,
    /// The last attempt failed in transport (connect, TLS, I/O or its attempt timeout).
    #[error("webhook delivery failed")]
    DeliveryFailed,
    /// Invalid limits or URL, or a host that did not resolve.
    #[error("webhook request invalid")]
    InvalidRequest,
    /// The total deadline expired.
    #[error("webhook delivery timed out")]
    Timeout,
}

/// Python `DEFAULT_MAX_BACKOFF_SECONDS`: the cap on any retry delay, Retry-After included.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Python `DEFAULT_RETRY_STATUSES`.
const RETRY_STATUSES: [u16; 5] = [429, 500, 502, 503, 504];

enum AttemptError {
    Transport,
    TooLarge,
    /// An unsupported coding or a corrupt encoded body; terminal, never retried.
    Undecodable,
}

impl From<DecodeError> for AttemptError {
    fn from(error: DecodeError) -> Self {
        match error {
            DecodeError::TooLarge => Self::TooLarge,
            DecodeError::Invalid => Self::Undecodable,
        }
    }
}

struct Reply {
    status: u16,
    /// The raw Retry-After value, parsed only when the retry wait begins.
    retry_after: Option<String>,
    body: Vec<u8>,
}

impl WebhookTransport<'_> {
    pub async fn execute(
        &self,
        request: WebhookRequest<'_>,
    ) -> Result<WebhookResponse, WebhookError> {
        let method = validate::method(request.method)?;
        let headers = validate::headers(request.headers)?;
        validate::limits(&request)?;
        let target = validate::target(request.url)?;
        let deadline = after(Instant::now(), request.total_timeout);
        let lookup = address::lookup(self.resolver, &target.host, target.literal, target.port);
        let addresses = timeout_at(deadline, lookup)
            .await
            .map_err(|_| WebhookError::Timeout)??;
        address::check(&addresses, request.allow_private_addresses)?;
        let clients = addresses
            .iter()
            .map(|address| pinned_client(&target, *address))
            .collect::<Result<Vec<_>, _>>()?;
        let build = |client: &Client| {
            let builder = client
                .request(method.clone(), target.url.clone())
                .headers(headers.clone())
                .header(HOST, target.host_header.clone());
            match request.body {
                Some(body) => builder.body(body.to_vec()),
                None => builder,
            }
        };
        deliver(&clients, build, &request, deadline, SystemTime::now).await
    }
}

/// A client that reaches the target only at one checked address.
///
/// A hostname stays in the URL, so TLS keeps reqwest's rustls defaults against it (webpki
/// roots, certificate and hostname verification); no verification override is ever applied.
/// Connections are never reused and the client never retries, so each attempt is one send.
fn pinned_client(target: &Target, address: SocketAddr) -> Result<Client, WebhookError> {
    let builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(retry::never())
        .pool_max_idle_per_host(0)
        // Decoding is ours, under the cap; these stay off however features unify.
        .no_gzip()
        .no_deflate()
        .no_brotli()
        .no_zstd();
    let builder = match target.literal {
        Some(_) => builder,
        None => builder.resolve_to_addrs(&target.host, &[address]),
    };
    builder.build().map_err(|_| WebhookError::Unavailable)
}

/// Python `_execute_with_client`: retries transport failures and retry statuses while
/// attempts remain, inside the total deadline.
async fn deliver(
    clients: &[Client],
    build: impl Fn(&Client) -> RequestBuilder,
    request: &WebhookRequest<'_>,
    deadline: Instant,
    wall_now: impl Fn() -> SystemTime,
) -> Result<WebhookResponse, WebhookError> {
    let mut retry_after: Option<String> = None;
    for attempt in 1..=request.max_attempts {
        if attempt > 1 {
            // An HTTP-date counts from the moment of the wait, after the body was read.
            let delay = retry_after
                .take()
                .and_then(|raw| parse_retry_after(&raw, wall_now()))
                .unwrap_or_else(|| backoff(request.retry_delay, attempt));
            if Instant::now() + delay >= deadline {
                return Err(WebhookError::Timeout);
            }
            sleep(delay).await;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(WebhookError::Timeout);
        }
        let attempt_deadline = deadline.min(after(now, request.attempt_timeout));
        let last = attempt == request.max_attempts;
        let send = send(clients, &build, request.max_response_bytes);
        match timeout_at(attempt_deadline, send).await {
            Err(_) if attempt_deadline == deadline => return Err(WebhookError::Timeout),
            Err(_) | Ok(Err(AttemptError::Transport)) if last => {
                return Err(WebhookError::DeliveryFailed);
            }
            Err(_) | Ok(Err(AttemptError::Transport)) => {}
            Ok(Err(AttemptError::TooLarge)) => return Err(WebhookError::ResponseTooLarge),
            Ok(Err(AttemptError::Undecodable)) => return Err(WebhookError::DeliveryFailed),
            Ok(Ok(reply)) if !last && RETRY_STATUSES.contains(&reply.status) => {
                retry_after = reply.retry_after;
            }
            Ok(Ok(reply)) => {
                return Ok(WebhookResponse {
                    status: reply.status,
                    body: reply.body,
                });
            }
        }
    }
    Err(WebhookError::DeliveryFailed)
}

/// Python `_send_to_addresses`: one attempt over the checked addresses in order.
///
/// Only a connect failure (TCP or TLS handshake), when nothing was sent, moves to the next
/// address; a failure after the request went out ends the attempt.
async fn send(
    clients: &[Client],
    build: impl Fn(&Client) -> RequestBuilder,
    limit: usize,
) -> Result<Reply, AttemptError> {
    for client in clients {
        match build(client).send().await {
            Ok(response) => return read(response, limit).await,
            Err(error) if error.is_connect() => {}
            Err(_) => return Err(AttemptError::Transport),
        }
    }
    Err(AttemptError::Transport)
}

/// Reads and decodes the body under the cap, which counts decoded bytes.
async fn read(mut response: Response, limit: usize) -> Result<Reply, AttemptError> {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut decoder = Decoder::new(response.headers(), limit)?;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AttemptError::Transport)?
    {
        decoder.write(&chunk)?;
    }
    let body = decoder.finish()?;
    Ok(Reply {
        status,
        retry_after,
        body,
    })
}

/// `now + duration`, saturating at a distant instant instead of overflowing.
fn after(now: Instant, duration: Duration) -> Instant {
    const DISTANT: Duration = Duration::from_secs(30 * 365 * 86_400);
    now.checked_add(duration.min(DISTANT)).unwrap_or(now)
}

/// Python `_retry_delay` without a Retry-After: `retry_delay * 2^(attempt - 2)`, capped.
fn backoff(retry_delay: Duration, attempt: usize) -> Duration {
    if retry_delay.is_zero() {
        return Duration::ZERO;
    }
    u32::try_from(attempt - 2)
        .ok()
        .and_then(|exponent| 2u32.checked_pow(exponent))
        .and_then(|factor| retry_delay.checked_mul(factor))
        .map_or(MAX_RETRY_DELAY, |delay| delay.min(MAX_RETRY_DELAY))
}

/// Python `utils.http_retry.parse_retry_after` with the 60 s cap: seconds (fractional,
/// negative or non-finite accepted, as `float()`) or an HTTP date, clamped to `0..=cap`.
fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let seconds = match value.parse::<f64>() {
        Ok(seconds) => seconds,
        Err(_) => {
            let at = httpdate::parse_http_date(value).ok()?;
            match at.duration_since(now) {
                Ok(ahead) => ahead.as_secs_f64(),
                Err(_) => 0.0,
            }
        }
    };
    if !seconds.is_finite() {
        return Some(MAX_RETRY_DELAY);
    }
    Some(Duration::from_secs_f64(
        seconds.clamp(0.0, MAX_RETRY_DELAY.as_secs_f64()),
    ))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use reqwest::Client;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::Instant;

    use super::{
        MAX_RETRY_DELAY, Resolution, Resolver, WebhookError, WebhookRequest, WebhookTransport,
        backoff, deliver, parse_retry_after,
    };

    struct Answer(Vec<IpAddr>);

    impl Resolver for Answer {
        fn resolve<'a>(&'a self, _host: &'a str, port: u16) -> Resolution<'a> {
            let answer = self.0.iter().map(|ip| SocketAddr::new(*ip, port)).collect();
            Box::pin(async move { Ok(answer) })
        }
    }

    /// A v4 and a v6 loopback listener on one port, so both answers share the URL's port.
    async fn dual_listeners() -> io::Result<(TcpListener, TcpListener)> {
        for _ in 0..16 {
            let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let port = v4.local_addr()?.port();
            if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
                return Ok((v4, v6));
            }
        }
        Err(io::Error::other("no port free on both loopback families"))
    }

    #[tokio::test]
    async fn a_failure_after_sending_never_moves_to_the_next_address() -> io::Result<()> {
        let (first, second) = dual_listeners().await?;
        let port = first.local_addr()?.port();
        let server = tokio::spawn(async move {
            let (connection, _) = first.accept().await?;
            let mut line = String::new();
            BufReader::new(connection).read_line(&mut line).await?;
            Ok::<_, io::Error>(line)
        });
        let answer = Answer(vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]);
        let url = format!("http://hook.example.test:{port}/x");
        let result = WebhookTransport { resolver: &answer }
            .execute(WebhookRequest {
                url: &url,
                method: "POST",
                headers: &[],
                body: Some(b"{}"),
                allow_private_addresses: true,
                max_response_bytes: 64,
                max_attempts: 1,
                attempt_timeout: Duration::from_secs(5),
                total_timeout: Duration::from_secs(5),
                retry_delay: Duration::ZERO,
            })
            .await;

        assert_eq!(result, Err(WebhookError::DeliveryFailed));
        assert_eq!(server.await??, "POST /x HTTP/1.1\r\n");
        let second = second.into_std()?;
        second.set_nonblocking(true)?;
        assert!(matches!(second.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        Ok(())
    }

    async fn retry_after_exchange(retry_after: &str, retry_now: SystemTime) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind retry fixture");
        let url = format!(
            "http://{}/hook",
            listener.local_addr().expect("local address")
        );
        let unavailable = format!(
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: {retry_after}\r\n\
             Content-Length: 4\r\nConnection: close\r\n\r\nbusy"
        );
        let server = tokio::spawn(async move {
            for response in [
                unavailable.as_bytes(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ] {
                let (stream, _) = listener.accept().await?;
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await? == 0 || line == "\r\n" {
                        break;
                    }
                }
                stream.get_mut().write_all(response).await?;
            }
            Ok::<_, io::Error>(())
        });
        let clients = [Client::builder()
            .no_proxy()
            .build()
            .expect("fixture client")];
        let request = WebhookRequest {
            url: &url,
            method: "GET",
            headers: &[],
            body: None,
            allow_private_addresses: true,
            max_response_bytes: 64,
            max_attempts: 2,
            attempt_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(5),
            retry_delay: Duration::from_secs(10),
        };
        let result = deliver(
            &clients,
            |client| client.get(&url),
            &request,
            Instant::now() + request.total_timeout,
            || retry_now,
        )
        .await;
        if result.is_err() {
            server.abort();
            let _ = server.await;
        } else {
            server
                .await
                .expect("retry fixture task")
                .expect("retry fixture I/O");
        }
        result.expect("retry fits inside the total timeout").status
    }

    #[tokio::test]
    async fn absolute_retry_after_uses_the_wall_clock_at_retry_time() {
        // Keep header receipt far from the retry date, then model the time after the body
        // was read by setting the retry clock one second before the advertised date.
        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(3600));
        let retry_now =
            httpdate::parse_http_date(&date).expect("fixture date") - Duration::from_secs(1);
        let start = Instant::now();
        assert_eq!(retry_after_exchange(&date, retry_now).await, 200);
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn numeric_retry_after_overrides_backoff() {
        assert_eq!(retry_after_exchange("0", UNIX_EPOCH).await, 200);
    }

    #[test]
    fn retry_after_matches_python_parsing_and_clamping() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let later = httpdate::fmt_http_date(now + Duration::from_secs(30));
        let earlier = httpdate::fmt_http_date(now - Duration::from_secs(30));
        let cases = [
            ("2", Some(Duration::from_secs(2))),
            (" 1.5 ", Some(Duration::from_millis(1500))),
            ("-3", Some(Duration::ZERO)),
            ("120", Some(MAX_RETRY_DELAY)),
            ("inf", Some(MAX_RETRY_DELAY)),
            ("nan", Some(MAX_RETRY_DELAY)),
            ("", None),
            ("soon", None),
            (later.as_str(), Some(Duration::from_secs(30))),
            (earlier.as_str(), Some(Duration::ZERO)),
        ];
        for (value, expected) in cases {
            assert_eq!(parse_retry_after(value, now), expected, "{value:?}");
        }
        assert!(parse_retry_after("1", SystemTime::now()).is_some());
    }

    #[test]
    fn backoff_doubles_from_the_base_and_caps() {
        let base = Duration::from_secs(1);
        assert_eq!(backoff(base, 2), base);
        assert_eq!(backoff(base, 4), Duration::from_secs(4));
        assert_eq!(backoff(base, 9), MAX_RETRY_DELAY);
        assert_eq!(backoff(base, usize::MAX), MAX_RETRY_DELAY);
        assert_eq!(backoff(Duration::ZERO, 40), Duration::ZERO);
    }
}
