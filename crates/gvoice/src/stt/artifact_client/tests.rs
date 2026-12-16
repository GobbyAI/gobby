use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Router, routing::any};
use reqwest::header::{HeaderMap, HeaderValue, LOCATION};
use reqwest::{Method, StatusCode, Url};
use tokio::{net::TcpListener, task::JoinHandle};

use super::{ArtifactClients, ArtifactRequest};
use crate::stt::artifact::lookup;

#[derive(Default)]
struct Hits {
    expected_request: AtomicUsize,
    destination: AtomicUsize,
}

async fn redirect_fixture(
    expected_method: Method,
) -> io::Result<(Url, Arc<Hits>, JoinHandle<io::Result<()>>)> {
    let hits = Arc::new(Hits::default());
    let artifact_hits = Arc::clone(&hits);
    let destination_hits = Arc::clone(&hits);
    let router = Router::new()
        .route(
            "/artifact",
            any(move |method: Method| {
                let status = if method == expected_method {
                    artifact_hits
                        .expected_request
                        .fetch_add(1, Ordering::Relaxed);
                    StatusCode::FOUND
                } else {
                    StatusCode::METHOD_NOT_ALLOWED
                };
                async move { (status, [(LOCATION, "/destination")]) }
            }),
        )
        .route(
            "/destination",
            any(move || {
                let destination_hits = Arc::clone(&destination_hits);
                async move {
                    destination_hits.destination.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}/artifact", listener.local_addr()?))
        .map_err(io::Error::other)?;
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    Ok((url, hits, server))
}

#[tokio::test]
async fn metadata_head_returns_redirect_without_following() -> io::Result<()> {
    let (url, hits, server) = redirect_fixture(Method::HEAD).await?;
    let result = ArtifactClients::new()?.send_metadata(url).await;
    server.abort();
    assert_eq!(result?.status(), StatusCode::FOUND);
    assert_eq!(hits.expected_request.load(Ordering::Relaxed), 1);
    assert_eq!(hits.destination.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn byte_get_refuses_redirect_without_following() -> io::Result<()> {
    let (url, hits, server) = redirect_fixture(Method::GET).await?;
    let result = ArtifactClients::new()?.send_bytes(url).await;
    server.abort();
    let error = result.expect_err("a byte response cannot redirect");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(hits.expected_request.load(Ordering::Relaxed), 1);
    assert_eq!(hits.destination.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn byte_location_requires_matching_metadata_and_approved_host() -> io::Result<()> {
    let artifact = lookup(ArtifactRequest::Vad).expect("VAD pin");
    let mut headers = HeaderMap::new();
    headers.insert("x-repo-commit", HeaderValue::from_static(artifact.revision));
    headers.insert(
        "x-linked-etag",
        HeaderValue::from_static("\"wrong-digest\""),
    );
    headers.insert(
        LOCATION,
        HeaderValue::from_static("https://us.aws.cdn.hf.co/artifact?fixture=synthetic"),
    );
    assert!(ArtifactClients::byte_url(ArtifactRequest::Vad, StatusCode::FOUND, &headers).is_err());

    let digest =
        HeaderValue::from_str(&format!("\"{}\"", artifact.sha256)).map_err(io::Error::other)?;
    headers.insert("x-linked-etag", digest);
    let admitted = ArtifactClients::byte_url(ArtifactRequest::Vad, StatusCode::FOUND, &headers)?;
    assert_eq!(admitted.host_str(), Some("us.aws.cdn.hf.co"));
    assert_eq!(admitted.query(), Some("fixture=synthetic"));

    headers.insert(
        LOCATION,
        HeaderValue::from_static("https://example.invalid/artifact"),
    );
    assert!(ArtifactClients::byte_url(ArtifactRequest::Vad, StatusCode::FOUND, &headers).is_err());
    Ok(())
}
