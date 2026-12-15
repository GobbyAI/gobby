use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use bytes::Bytes;
use gobby_ai::host::{HostRequest, HostResponse, HostTimeouts, TransportError};
use gobby_core::route_family::BoxFut;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ClientConfig;

use crate::ai_transport::{AiHttpTransport, Destination, PeerScope, Resolve};
use crate::front_door::tls::{pinned_client_config, server_config};

const FIXTURE_LIMIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct FixtureResolver {
    address: Option<SocketAddr>,
    calls: AtomicUsize,
}

impl Resolve for FixtureResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFut<'a, io::Result<Vec<SocketAddr>>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let address = self
                .address
                .filter(|address| host == "provider.invalid" && port == address.port())
                .ok_or_else(|| io::Error::other("unmapped fixture address"))?;
            Ok(vec![address])
        })
    }
}

fn request(url: String) -> HostRequest {
    HostRequest {
        method: Method::GET,
        url,
        headers: HeaderMap::new(),
        body: Bytes::new(),
        timeouts: HostTimeouts {
            connect: FIXTURE_LIMIT,
            read: FIXTURE_LIMIT,
        },
    }
}

fn client_config() -> ClientConfig {
    let fixture = rcgen::generate_simple_self_signed(vec!["provider.invalid".to_owned()]).unwrap();
    pinned_client_config(fixture.cert.pem().as_bytes()).unwrap()
}

fn transport(base: &str, scope: PeerScope, max_body: usize) -> AiHttpTransport {
    AiHttpTransport::new(
        vec![Destination::new(base, scope).expect("valid fixture origin")],
        Arc::new(FixtureResolver::default()),
        client_config(),
        max_body,
    )
}

async fn read_request(stream: &mut (impl AsyncRead + Unpin), body: &[u8]) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0; 512];
    while request.len() < 4096 {
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0, "fixture connection closed before the request");
        request.extend_from_slice(&chunk[..count]);
        if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") && request.ends_with(body) {
            return request;
        }
    }
    panic!("fixture request exceeded its read budget");
}

async fn respond(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    request_body: &[u8],
    response: &[u8],
) -> Vec<u8> {
    let request = read_request(&mut stream, request_body).await;
    stream.write_all(response).await.unwrap();
    request
}

async fn hold_response(
    listener: &TcpListener,
    send: &mut BoxFut<'_, Result<HostResponse, TransportError>>,
) -> TcpStream {
    tokio::select! {
        result = send => panic!("send completed before the fixture could respond: {result:?}"),
        socket = timeout(FIXTURE_LIMIT, async {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket, b"").await;
            socket
        }) => socket.expect("fixture received a request"),
    }
}

async fn expect_peer_closed(socket: &mut TcpStream) {
    assert_eq!(
        timeout(FIXTURE_LIMIT, socket.read(&mut [0; 1]))
            .await
            .expect("fixture connection did not close")
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn http_round_trip_preserves_request_and_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("http://{address}");
    let adapter = transport(&origin, PeerScope::Loopback, 64);
    let mut outbound = request(format!("{origin}/models?view=compact"));
    outbound.method = Method::POST;
    outbound
        .headers
        .insert("x-fixture", HeaderValue::from_static("fixture-value"));
    outbound.body = Bytes::from_static(b"fixture-body");

    let (result, incoming) = tokio::join!(
        adapter.send(outbound),
        timeout(FIXTURE_LIMIT, async {
            let (socket, _) = listener.accept().await.unwrap();
            respond(
            socket,
            b"fixture-body",
            b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\nX-Fixture: reply\r\nConnection: close\r\n\r\nok",
        ).await
        })
    );

    let response = result.expect("granted loopback request succeeded");
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(response.headers["x-fixture"], "reply");
    assert_eq!(response.body.as_ref(), b"ok");
    let incoming = String::from_utf8(incoming.expect("fixture received a request")).unwrap();
    assert!(incoming.starts_with("POST /models?view=compact HTTP/1.1\r\n"));
    assert!(
        incoming
            .to_ascii_lowercase()
            .contains(&format!("\r\nhost: {address}\r\n"))
    );
    assert!(
        incoming
            .to_ascii_lowercase()
            .contains("\r\nx-fixture: fixture-value\r\n")
    );
    assert!(incoming.ends_with("\r\n\r\nfixture-body"));
}

#[tokio::test]
async fn ungranted_origin_has_fixed_error_before_resolution() {
    let resolver = Arc::new(FixtureResolver::default());
    let adapter = AiHttpTransport::new(
        vec![Destination::new("http://provider.invalid:8080", PeerScope::Loopback).unwrap()],
        resolver.clone(),
        client_config(),
        64,
    );

    let error = adapter
        .send(request("http://provider.invalid:8081/models".into()))
        .await
        .unwrap_err();

    assert_eq!(
        error,
        TransportError::Other("AI transport destination is not authorized".into())
    );
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn public_destination_refuses_a_loopback_resolution() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("http://provider.invalid:{}", address.port());
    let resolver = Arc::new(FixtureResolver {
        address: Some(address),
        ..Default::default()
    });
    let adapter = AiHttpTransport::new(
        vec![Destination::new(&origin, PeerScope::Public).unwrap()],
        resolver.clone(),
        client_config(),
        64,
    );
    let (result, incoming) = tokio::join!(
        adapter.send(request(origin)),
        timeout(Duration::from_millis(50), listener.accept())
    );

    assert_eq!(
        result.unwrap_err(),
        TransportError::Other("AI transport peer is outside the destination scope".into())
    );
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
    assert!(
        incoming.is_err(),
        "public scope connected to a loopback fixture"
    );
}

#[tokio::test]
async fn https_round_trip_verifies_the_origin_name() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("https://provider.invalid:{}", address.port());
    let fixture = rcgen::generate_simple_self_signed(vec!["provider.invalid".to_owned()]).unwrap();
    let cert = fixture.cert.pem();
    let key = fixture.key_pair.serialize_pem();
    let acceptor = TlsAcceptor::from(Arc::new(
        server_config(cert.as_bytes(), key.as_bytes()).unwrap(),
    ));
    let adapter = AiHttpTransport::new(
        vec![Destination::new(&origin, PeerScope::Loopback).unwrap()],
        Arc::new(FixtureResolver {
            address: Some(address),
            ..Default::default()
        }),
        pinned_client_config(cert.as_bytes()).unwrap(),
        64,
    );
    let (result, incoming) = tokio::join!(
        adapter.send(request(format!("{origin}/models"))),
        timeout(FIXTURE_LIMIT, async {
            let (socket, _) = listener.accept().await.unwrap();
            let tls = acceptor
                .accept(socket)
                .await
                .expect("fixture TLS handshake");
            respond(
                tls,
                b"",
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            )
            .await
        })
    );

    assert_eq!(
        result.expect("pinned origin responded").body.as_ref(),
        b"ok"
    );
    assert!(
        incoming
            .expect("TLS fixture received a request")
            .starts_with(b"GET /models HTTP/1.1\r\n")
    );
}

#[tokio::test]
async fn response_body_is_bounded() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let adapter = transport(&origin, PeerScope::Loopback, 4);
    let (result, incoming) = tokio::join!(
        adapter.send(request(origin)),
        timeout(FIXTURE_LIMIT, async {
            let (socket, _) = listener.accept().await.unwrap();
            respond(socket, b"", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").await
        })
    );

    assert_eq!(
        result.unwrap_err(),
        TransportError::Other("AI transport response exceeds the size limit".into())
    );
    incoming.expect("fixture received a request");
}

#[tokio::test]
async fn tls_refuses_a_trusted_certificate_for_a_different_name() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("https://provider.invalid:{}", address.port());
    let fixture = rcgen::generate_simple_self_signed(vec!["other.invalid".to_owned()]).unwrap();
    let cert = fixture.cert.pem();
    let key = fixture.key_pair.serialize_pem();
    let acceptor = TlsAcceptor::from(Arc::new(
        server_config(cert.as_bytes(), key.as_bytes()).unwrap(),
    ));
    let adapter = AiHttpTransport::new(
        vec![Destination::new(&origin, PeerScope::Loopback).unwrap()],
        Arc::new(FixtureResolver {
            address: Some(address),
            ..Default::default()
        }),
        pinned_client_config(cert.as_bytes()).unwrap(),
        64,
    );
    let (result, handshake) = tokio::join!(
        adapter.send(request(origin)),
        timeout(FIXTURE_LIMIT, async {
            let (socket, _) = listener.accept().await.unwrap();
            acceptor.accept(socket).await
        })
    );

    assert_eq!(
        result.unwrap_err(),
        TransportError::Connect("AI transport TLS handshake failed".into())
    );
    assert!(handshake.expect("fixture attempted TLS").is_err());
}

#[tokio::test]
async fn redirect_response_is_returned_without_opening_another_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let next = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let next_origin = format!("http://{}", next.local_addr().unwrap());
    let location = format!("{next_origin}/models");
    let adapter = AiHttpTransport::new(
        [&origin, &next_origin]
            .into_iter()
            .map(|base| Destination::new(base, PeerScope::Loopback).unwrap())
            .collect(),
        Arc::new(FixtureResolver::default()),
        client_config(),
        64,
    );
    let response = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let (result, incoming) = tokio::join!(
        adapter.send(request(origin)),
        timeout(FIXTURE_LIMIT, async {
            let (socket, _) = listener.accept().await.unwrap();
            respond(socket, b"", response.as_bytes()).await
        })
    );

    let result = result.expect("received the original redirect response");
    assert_eq!(result.status, StatusCode::FOUND);
    assert_eq!(result.headers["location"], location.as_str());
    incoming.expect("fixture received a request");
    assert!(
        timeout(Duration::from_millis(50), next.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn close_cancels_an_inflight_read_and_rejects_later_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let adapter = transport(&origin, PeerScope::Loopback, 64);
    let mut send = adapter.send(request(origin.clone()));
    let mut socket = hold_response(&listener, &mut send).await;

    adapter.close();
    let closed = TransportError::Other("AI transport is closed".into());
    assert_eq!(
        timeout(FIXTURE_LIMIT, send).await.unwrap().unwrap_err(),
        closed
    );
    expect_peer_closed(&mut socket).await;
    assert_eq!(adapter.send(request(origin)).await.unwrap_err(), closed);
}

#[tokio::test]
async fn dropping_the_request_closes_its_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let adapter = transport(&origin, PeerScope::Loopback, 64);
    let mut send = adapter.send(request(origin));
    let mut socket = hold_response(&listener, &mut send).await;

    drop(send);

    assert_eq!(
        timeout(FIXTURE_LIMIT, socket.read(&mut [0; 1]))
            .await
            .expect("fixture connection did not close")
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn response_deadline_closes_a_stalled_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let adapter = transport(&origin, PeerScope::Loopback, 64);
    let mut outbound = request(origin);
    outbound.timeouts.read = Duration::from_millis(250);
    let mut send = adapter.send(outbound);
    let mut socket = hold_response(&listener, &mut send).await;

    let result = timeout(FIXTURE_LIMIT, send)
        .await
        .expect("response deadline");

    assert_eq!(result.unwrap_err(), TransportError::Timeout);
    expect_peer_closed(&mut socket).await;
}

#[test]
fn response_debug_shows_metadata_without_payload() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-fixture",
        HeaderValue::from_static("fixture-header-value"),
    );
    let response = HostResponse {
        status: StatusCode::CREATED,
        headers,
        body: Bytes::from_static(b"fixture-body"),
    };

    let diagnostic = format!("{response:?}");

    assert!(
        !diagnostic.contains("fixture-header-value"),
        "header value exposed"
    );
    assert!(!diagnostic.contains("fixture-body"), "body exposed");
    assert!(diagnostic.contains("201"));
    assert!(diagnostic.contains("x-fixture"));
    assert!(diagnostic.contains("body_len: 12"));
}

#[test]
fn explicit_ports_must_be_valid_and_nonzero() {
    for base in [
        "http://127.0.0.1:",
        "http://127.0.0.1:0",
        "http://127.0.0.1:65536",
        "http://127.0.0.1:99999",
        "http://provider.invalid:",
        "https://provider.invalid:0",
        "http://[::1]:",
    ] {
        assert!(
            Destination::new(base, PeerScope::Loopback).is_none(),
            "{base} was accepted"
        );
    }
    for base in [
        "http://127.0.0.1:8080",
        "http://127.0.0.1:65535",
        "https://provider.invalid",
        "http://[::1]:8080",
    ] {
        assert!(
            Destination::new(base, PeerScope::Loopback).is_some(),
            "{base} was refused"
        );
    }
}

#[test]
fn public_scope_admits_global_unicast_only() {
    use crate::ai_transport::peer_in_scope;
    use std::net::IpAddr;

    for refused in [
        "127.0.0.1",
        "10.0.0.1",
        "100.64.0.1",
        "169.254.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "::7f00:1",
        "::a00:1",
        "64:ff9b::a00:1",
        "::ffff:10.0.0.1",
        "::ffff:127.0.0.1",
        "2002:a00:1::1",
        "2001:db8::1",
        "fc00::1",
        "fe80::1",
        "ff02::1",
        "ff0e::1",
    ] {
        let ip: IpAddr = refused.parse().unwrap();
        assert!(!peer_in_scope(PeerScope::Public, ip), "{refused} admitted");
    }
    for admitted in ["1.1.1.1", "::ffff:1.1.1.1", "2606:4700::1111"] {
        let ip: IpAddr = admitted.parse().unwrap();
        assert!(peer_in_scope(PeerScope::Public, ip), "{admitted} refused");
    }
}

#[tokio::test]
async fn unrepresentable_budgets_are_refused_before_resolution() {
    let resolver = Arc::new(FixtureResolver::default());
    let adapter = AiHttpTransport::new(
        vec![Destination::new("http://provider.invalid:8080", PeerScope::Loopback).unwrap()],
        resolver.clone(),
        client_config(),
        64,
    );
    let out_of_range = TransportError::Other(crate::ai_transport::TIMEOUT_OUT_OF_RANGE.into());

    for (connect, read) in [
        (Duration::MAX, FIXTURE_LIMIT),
        (FIXTURE_LIMIT, Duration::MAX),
    ] {
        let mut outbound = request("http://provider.invalid:8080/models".into());
        outbound.timeouts = HostTimeouts { connect, read };
        assert_eq!(adapter.send(outbound).await.unwrap_err(), out_of_range);
    }
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);
}
