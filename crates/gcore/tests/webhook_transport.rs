use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::webhook_transport::{
    Resolution, Resolver, WebhookError, WebhookRequest, WebhookResponse, WebhookTransport,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const HOST: &str = "webhook.example.test";
const PROXY_CHILD: &str = "GOBBY_WEBHOOK_PROXY_FIXTURE_CHILD";
const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

struct StaticDns {
    addresses: Vec<IpAddr>,
    queries: Mutex<Vec<(String, u16)>>,
}

impl StaticDns {
    fn new(addresses: Vec<IpAddr>) -> Self {
        Self {
            addresses,
            queries: Mutex::default(),
        }
    }
}

impl Resolver for StaticDns {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> Resolution<'a> {
        Box::pin(async move {
            self.queries
                .lock()
                .expect("fixture queries")
                .push((host.to_owned(), port));
            Ok(self
                .addresses
                .iter()
                .map(|ip| SocketAddr::new(*ip, port))
                .collect())
        })
    }
}

fn request(url: &str) -> WebhookRequest<'_> {
    WebhookRequest {
        url,
        method: "GET",
        headers: &[],
        body: None,
        allow_private_addresses: false,
        max_response_bytes: 64,
        max_attempts: 1,
        attempt_timeout: Duration::from_secs(5),
        total_timeout: Duration::from_secs(5),
        retry_delay: Duration::ZERO,
    }
}

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn assert_no_connection(listener: TcpListener) -> Result<()> {
    let listener = listener.into_std()?;
    let result = listener.accept();
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

fn respond(listener: TcpListener, response: impl Into<Vec<u8>>) -> JoinHandle<Result<Vec<String>>> {
    let response = response.into();
    tokio::spawn(async move {
        let (connection, _) = listener.accept().await?;
        let mut connection = BufReader::new(connection);
        let mut request = Vec::new();
        loop {
            let mut line = String::new();
            if connection.read_line(&mut line).await? == 0 || line == "\r\n" {
                break;
            }
            request.push(line);
        }
        connection.get_mut().write_all(&response).await?;
        Ok(request)
    })
}

#[tokio::test]
async fn loopback_fixture_returns_the_expected_wire_response() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}/fixture", listener.local_addr()?);
    let server = respond(listener, OK.to_owned());
    let client = reqwest::Client::builder().no_proxy().build()?;
    let reply = client.get(url).send().await?;

    assert_eq!(reply.status(), 200);
    assert_eq!(reply.text().await?, "ok");
    assert_eq!(server.await??[0], "GET /fixture HTTP/1.1\r\n");
    Ok(())
}

#[tokio::test]
async fn all_addresses_validated_before_connect() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let url = format!("http://{HOST}:{port}/fixture");
    // Include the pinned loopback listener in an otherwise global DNS answer.
    let dns = StaticDns::new(vec![IpAddr::V4(Ipv4Addr::new(192, 0, 0, 9)), loopback()]);
    let transport = WebhookTransport { resolver: &dns };

    assert_eq!(
        transport.execute(request(&url)).await,
        Err(WebhookError::AddressRefused)
    );
    assert_eq!(
        *dns.queries.lock().expect("fixture queries"),
        [(HOST.to_owned(), port)]
    );
    assert_no_connection(listener)
}

#[tokio::test]
async fn private_mode_pins_https_and_preserves_name() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let url = format!("https://{HOST}:{port}/fixture");
    let dns = StaticDns::new(vec![loopback()]);
    let transport = WebhookTransport { resolver: &dns };
    // Capture the first TLS record, then close without supplying a certificate.
    let server = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await?;
        let mut header = [0; 5];
        connection.read_exact(&mut header).await?;
        let size = u16::from_be_bytes([header[3], header[4]]);
        let mut body = vec![0; usize::from(size)];
        connection.read_exact(&mut body).await?;
        Ok::<_, io::Error>((header[0], body))
    });
    let result = transport
        .execute(WebhookRequest {
            allow_private_addresses: true,
            ..request(&url)
        })
        .await;

    assert_eq!(result, Err(WebhookError::DeliveryFailed));
    let (record_type, hello) = tokio::time::timeout(Duration::from_secs(5), server).await???;
    assert_eq!(
        record_type, 22,
        "the pinned address receives a TLS handshake"
    );
    assert_eq!(
        hello.first(),
        Some(&1),
        "the first handshake is ClientHello"
    );
    assert!(
        hello
            .windows(HOST.len())
            .any(|part| part == HOST.as_bytes()),
        "ClientHello carries the original hostname"
    );
    assert_eq!(
        *dns.queries.lock().expect("fixture queries"),
        [(HOST.to_owned(), port)]
    );
    Ok(())
}

#[test]
fn pinned_failover_and_no_redirect_or_environment_proxy() -> Result<()> {
    if std::env::var_os(PROXY_CHILD).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(proxy_fixture_child());
    }
    let proxy = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    proxy.set_nonblocking(true)?;
    let proxy_url = format!("http://{}", proxy.local_addr()?);
    let result = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "pinned_failover_and_no_redirect_or_environment_proxy",
            "--nocapture",
        ])
        .env(PROXY_CHILD, "1")
        .env("HTTP_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()?;

    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(matches!(proxy.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

async fn proxy_fixture_child() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let redirect = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let response = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{}/unexpected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        redirect.local_addr()?
    );
    let server = respond(listener, response);
    let url = format!("http://{HOST}:{port}/fixture");
    let dns = StaticDns::new(vec![IpAddr::V6(Ipv6Addr::LOCALHOST), loopback()]);
    let transport = WebhookTransport { resolver: &dns };
    let result = transport
        .execute(WebhookRequest {
            allow_private_addresses: true,
            ..request(&url)
        })
        .await;

    assert_eq!(
        result,
        Ok(WebhookResponse {
            status: 302,
            body: vec![]
        })
    );
    let captured = server.await??;
    let host_header = format!("host: {HOST}:{port}\r\n");
    assert!(
        captured
            .iter()
            .any(|line| line.eq_ignore_ascii_case(&host_header))
    );
    assert_eq!(
        *dns.queries.lock().expect("fixture queries"),
        [(HOST.to_owned(), port)]
    );
    assert_no_connection(redirect)
}

#[tokio::test]
async fn hostile_headers_methods_and_chunked_over_limit() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{HOST}:{}/fixture", listener.local_addr()?.port());
    let dns = StaticDns::new(vec![loopback()]);
    let transport = WebhookTransport { resolver: &dns };
    let invalid_method = transport
        .execute(WebhookRequest {
            allow_private_addresses: true,
            method: "TRACE",
            ..request(&url)
        })
        .await;
    let invalid_header = transport
        .execute(WebhookRequest {
            allow_private_addresses: true,
            headers: &[("x-probe", "fixture\r\nInjected: value")],
            ..request(&url)
        })
        .await;
    assert_eq!(
        (invalid_method, invalid_header),
        (
            Err(WebhookError::MethodRefused),
            Err(WebhookError::HeaderRefused)
        )
    );
    assert_no_connection(listener)?;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{HOST}:{}/fixture", listener.local_addr()?.port());
    let server = respond(listener, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n".to_owned());
    let result = transport
        .execute(WebhookRequest {
            allow_private_addresses: true,
            max_response_bytes: 5,
            ..request(&url)
        })
        .await;
    assert_eq!(result, Err(WebhookError::ResponseTooLarge));
    server.await.context("join chunked response fixture")??;
    Ok(())
}

const BLOCK_DECISION: &[u8] = br#"{"decision":"block"}"#;
// Python gzip.compress(BLOCK_DECISION, mtime=0) and zlib.compress(BLOCK_DECISION).
const GZIP_DECISION: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xab\x56\x4a\x49\x4d\xce\
    \x2c\xce\xcc\xcf\x53\xb2\x52\x4a\xca\xc9\x4f\xce\x56\xaa\x05\x00\x1c\x55\x3a\x7f\x14\x00\x00\x00";
const DEFLATE_DECISION: &[u8] = b"\x78\x9c\xab\x56\x4a\x49\x4d\xce\x2c\xce\xcc\xcf\x53\xb2\
    \x52\x4a\xca\xc9\x4f\xce\x56\xaa\x05\x00\x4b\x34\x07\x14";
// Python gzip.compress(b"x" * 512, mtime=0).
const GZIP_LARGE: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xab\xa8\x18\x05\x23\x19\
    \x00\x00\x5d\x6d\x0b\x3b\x00\x02\x00\x00";

async fn encoded_exchange(
    coding: &str,
    body: &[u8],
    limit: usize,
) -> Result<(Result<WebhookResponse, WebhookError>, Vec<String>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{HOST}:{}/fixture", listener.local_addr()?.port());
    let mut wire = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: {coding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    wire.extend_from_slice(body);
    let server = respond(listener, wire);
    let dns = StaticDns::new(vec![loopback()]);
    let response = WebhookTransport { resolver: &dns }
        .execute(WebhookRequest {
            allow_private_addresses: true,
            max_response_bytes: limit,
            ..request(&url)
        })
        .await;
    let captured = tokio::time::timeout(Duration::from_secs(5), server).await???;
    Ok((response, captured))
}

#[tokio::test]
async fn gzip_webhook_response_exposes_the_blocking_decision() -> Result<()> {
    let (response, request) = encoded_exchange("gzip", GZIP_DECISION, 64).await?;
    assert_eq!(
        response,
        Ok(WebhookResponse {
            status: 200,
            body: BLOCK_DECISION.to_vec(),
        })
    );
    assert!(
        request
            .iter()
            .any(|line| { line.eq_ignore_ascii_case("accept-encoding: gzip, deflate\r\n") })
    );
    Ok(())
}

#[tokio::test]
async fn deflate_webhook_response_exposes_the_blocking_decision() -> Result<()> {
    let (response, _) = encoded_exchange("deflate", DEFLATE_DECISION, 64).await?;
    assert_eq!(
        response,
        Ok(WebhookResponse {
            status: 200,
            body: BLOCK_DECISION.to_vec(),
        })
    );
    Ok(())
}

#[tokio::test]
async fn gzip_webhook_response_cap_counts_decoded_bytes() -> Result<()> {
    let (response, _) = encoded_exchange("gzip", GZIP_LARGE, 64).await?;
    assert_eq!(response, Err(WebhookError::ResponseTooLarge));
    Ok(())
}

#[tokio::test]
async fn invalid_gzip_checksum_refuses_the_response() -> Result<()> {
    let mut corrupt = GZIP_DECISION.to_vec();
    let checksum = corrupt.len() - 8;
    corrupt[checksum] ^= 1;
    let (response, _) = encoded_exchange("gzip", &corrupt, 64).await?;
    assert_eq!(response, Err(WebhookError::DeliveryFailed));
    Ok(())
}

#[tokio::test]
async fn unsupported_content_encoding_cannot_supply_a_decision() -> Result<()> {
    let (response, _) = encoded_exchange("br", BLOCK_DECISION, 64).await?;
    assert_eq!(response, Err(WebhookError::DeliveryFailed));
    Ok(())
}
