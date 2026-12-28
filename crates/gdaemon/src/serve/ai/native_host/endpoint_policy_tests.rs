use std::io::Write;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::timeout;

use super::super::{publish_ai_config, tests::active_state};
use super::tests::{generation_fixture, generation_request, publish_endpoint};
use super::*;
use crate::ai_transport::{Resolve, validate_destination};

struct FixtureAnswer {
    ip: IpAddr,
    queries: AtomicUsize,
}

impl FixtureAnswer {
    fn new(ip: &str) -> Self {
        Self {
            ip: ip.parse().unwrap(),
            queries: AtomicUsize::new(0),
        }
    }
}

impl Resolve for FixtureAnswer {
    fn resolve<'a>(
        &'a self,
        _: &'a str,
        port: u16,
    ) -> BoxFut<'a, std::io::Result<Vec<SocketAddr>>> {
        assert_eq!(port, 8443);
        self.queries.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(vec![SocketAddr::new(self.ip, 8080)]) })
    }
}

async fn checked(base: &str, resolver: &FixtureAnswer) -> Result<Vec<SocketAddr>, TransportError> {
    let (publisher, mut active) = watch::channel(None);
    publish_endpoint(&publisher, 1, base);
    let snapshot = active.borrow().clone().unwrap();
    let (_, destination) =
        endpoint_destination(&mut active, &snapshot, "fixture").ok_or_else(refused)?;
    validate_destination(&destination, resolver).await
}

#[tokio::test]
async fn literal_model_peers_are_checked_without_lookup() {
    let cases = [
        ("http", "10.1.2.3", true),
        ("http", "[fd00::1]", true),
        ("http", "8.8.8.8", false),
        ("http", "169.254.169.254", false),
        ("http", "100.100.100.200", false),
        ("http", "[fd00:ec2::254]", false),
        ("http", "[::ffff:169.254.169.254]", false),
        ("http", "0.0.0.0", false),
        ("http", "[::]", false),
        ("http", "127.0.0.1", true),
        ("https", "10.1.2.3", true),
        ("https", "169.254.169.254", false),
    ];
    let resolver = FixtureAnswer::new("8.8.8.8");
    let mut actual = Vec::new();
    for (scheme, host, _) in cases {
        let result = checked(&format!("{scheme}://{host}:8443/v1"), &resolver).await;
        if let Ok(peers) = &result {
            assert_eq!(
                peers,
                &[format!("{host}:8443").parse::<SocketAddr>().unwrap()]
            );
        }
        actual.push((scheme, host, result.is_ok()));
        assert_eq!(resolver.queries.load(Ordering::Relaxed), 0, "{host}");
    }
    assert_eq!(actual, cases);
}

#[tokio::test]
async fn named_model_loopback_and_https_keep_separate_scopes() {
    let https = "https://model.fixture.invalid:8443/v1";
    for (base, peer, allowed) in [
        ("http://localhost:8443/v1", "127.0.0.1", true),
        ("http://localhost:8443/v1", "::1", true),
        ("http://localhost:8443/v1", "10.1.2.3", false),
        (https, "127.0.0.1", false),
        (https, "::1", false),
        (https, "::ffff:127.0.0.1", false),
        (https, "169.254.10.2", false),
        (https, "169.254.169.254", false),
        (https, "fe80::1", false),
    ] {
        let resolver = FixtureAnswer::new(peer);
        let result = checked(base, &resolver).await;
        assert_eq!(result.is_ok(), allowed, "{base} peer {peer}: {result:?}");
        assert_eq!(
            resolver.queries.load(Ordering::Relaxed),
            1,
            "{base} peer {peer}"
        );
    }
}

async fn reply(listener: &TcpListener) -> Vec<u8> {
    timeout(Duration::from_secs(2), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let mut chunk = [0; 512];
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&chunk[..count]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        request
    })
    .await
    .expect("model fixture received the request")
}

#[tokio::test]
async fn health_probe_reaches_private_http_and_refuses_public_http() {
    let (publisher, active) = watch::channel(None);
    let resolver = Arc::new(FixtureAnswer::new("10.1.2.3"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host = generation_fixture(
        active.clone(),
        resolver.clone(),
        move |peer| {
            assert_eq!(peer, "10.1.2.3:8443".parse().unwrap());
            address
        },
        None,
    );
    publish_endpoint(&publisher, 1, "http://8.8.8.8:8443/v1");
    let public = active.borrow().clone().unwrap();
    let mut request = generation_request("http://8.8.8.8:8443/v1/models".into());
    request.method = Method::GET;
    request.body = bytes::Bytes::new();
    assert!(
        EndpointHealthHttp::send(&host, public, "fixture".to_owned(), request)
            .await
            .is_err()
    );
    assert_eq!(resolver.queries.load(Ordering::Relaxed), 0);

    publish_endpoint(&publisher, 2, "http://model.fixture.invalid:8443/v1");
    let private = active.borrow().clone().unwrap();
    let mut request = generation_request("http://model.fixture.invalid:8443/v1/models".into());
    request.method = Method::GET;
    request.body = bytes::Bytes::new();
    let probe = async {
        EndpointHealthHttp::send(&host, private, "fixture".to_owned(), request)
            .await
            .expect("configured private HTTP health probe")
    };
    let (response, request) = tokio::join!(probe, reply(&listener));
    assert_eq!(response.body.as_ref(), b"ok");
    assert!(request.starts_with(b"GET /v1/models HTTP/1.1\r\n"));
    assert_eq!(resolver.queries.load(Ordering::Relaxed), 1);
}

#[derive(Clone, Default)]
struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for TraceBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        Write::write(&mut *self.0.lock().unwrap(), bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn private_plaintext_warning_is_scoped_and_redacted() {
    let trace = TraceBuffer::default();
    let writer = trace.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (publisher, active) = watch::channel(None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let host = generation_fixture(
            active.clone(),
            Arc::new(FixtureAnswer::new("10.1.2.3")),
            move |_| address,
            None,
        );
        let base = "http://model.fixture.invalid:8443/v1";
        let published = |revision| {
            publish_ai_config(
                Some(active_state(
                    revision,
                    serde_json::json!({
                        "ai.generation.endpoints.fixture.api_base": base,
                        "ai.generation.endpoints.fixture.model": "fixture-model",
                        "ai.generation.endpoints.other.api_base": base,
                        "ai.generation.endpoints.other.model": "other-model",
                    }),
                )),
                "fixture",
                &publisher,
                &AtomicBool::new(false),
            );
            active.borrow().clone().unwrap()
        };
        for (revision, endpoints) in [
            (1_i64, &[("other", 1), ("fixture", 2), ("fixture", 2)][..]),
            (2, &[("fixture", 3)][..]),
        ] {
            let snapshot = published(revision);
            if revision == 1 {
                let mut request =
                    generation_request("http://model.fixture.invalid:8443/v1/models".into());
                request.method = Method::GET;
                request.body = bytes::Bytes::new();
                let probe =
                    EndpointHealthHttp::send(&host, snapshot.clone(), "other".into(), request);
                let (response, _) = tokio::join!(probe, reply(&listener));
                assert_eq!(response.unwrap().body.as_ref(), b"ok");
            }
            for (endpoint, warnings) in endpoints {
                let send = async {
                    host.send_generation(&snapshot, endpoint, true, generation_request(base.into()))
                        .await
                        .expect("configured private HTTP generation")
                };
                let (response, _) = tokio::join!(send, reply(&listener));
                assert_eq!(response.body.as_ref(), b"ok");
                let captured = trace.0.lock().unwrap();
                assert_eq!(
                    captured.iter().filter(|byte| **byte == b'\n').count(),
                    *warnings
                );
            }
        }
        let before = trace.0.lock().unwrap().clone();
        for (revision, base) in [
            (3, "http://127.0.0.1:8443/v1"),
            (4, "https://model.fixture.invalid:8443/v1"),
        ] {
            publish_endpoint(&publisher, revision, base);
            let snapshot = active.borrow().clone().unwrap();
            let send =
                host.send_generation(&snapshot, "fixture", true, generation_request(base.into()));
            if base.starts_with("https:") {
                let close = async {
                    let (socket, _) = timeout(Duration::from_secs(2), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                    drop(socket);
                };
                let (result, ()) = tokio::join!(send, close);
                assert!(matches!(
                    result,
                    Err(GenerationTransportError::Hop(TransportError::Connect(message)))
                        if message == crate::ai_transport::TLS_FAILED
                ));
            } else {
                let (result, _) = tokio::join!(send, reply(&listener));
                assert_eq!(result.unwrap().body.as_ref(), b"ok");
            }
        }
        assert_eq!(*trace.0.lock().unwrap(), before);
        let warning = String::from_utf8(before).unwrap();
        assert_eq!(warning.lines().count(), 3, "{warning}");
        assert!(warning.lines().all(|line| line.contains("plaintext HTTP")));
        for private in [
            "model.fixture.invalid",
            "8443",
            "/v1",
            "fixture-key",
            "fixture prompt",
        ] {
            assert!(!warning.contains(private), "{warning}");
        }
    });
}
