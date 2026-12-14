//! The node's hub as the files owner the Projects family relays attachments to.

use axum::body::Body;
use axum::http::{Request, Response};
use gobby_core::route_family::BoxFut;
use gobby_projects::files_owner::FilesOwner;

use super::relay::HubRelay;

#[cfg(all(test, unix))]
async fn forward_history_delete(
    _owner: Option<&HubRelay>,
    _request: Request<Body>,
    _read_credentials: impl FnOnce() -> Result<
        axum::http::HeaderMap,
        gobby_projects::files_owner::HistoryDeleteError,
    >,
) -> Result<Response<Body>, gobby_projects::files_owner::HistoryDeleteError> {
    Err(gobby_projects::files_owner::HistoryDeleteError::Unavailable)
}

impl FilesOwner for HubRelay {
    fn forward(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        Box::pin(HubRelay::forward(self, request))
    }
}

/// Whether a node serves the attachment relay: only where its route map makes the Projects
/// family Native. Otherwise attachment requests take the plain hub relay.
#[cfg(unix)]
pub(crate) fn serves_attachments(
    routes: &std::collections::BTreeMap<String, gobby_core::bootstrap::RouteBackend>,
) -> bool {
    super::registry::activation_plan(&[&gobby_projects::PROJECTS], routes)
        .iter()
        .all(|entry| entry.backend == gobby_core::bootstrap::RouteBackend::Native)
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::header::{AUTHORIZATION, LOCATION};
    use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
    use axum::routing::{any, delete};
    use gobby_core::bootstrap::RouteBackend;
    use gobby_projects::files_owner::HistoryDeleteError;
    use tokio::net::TcpListener;

    use super::{HubRelay, forward_history_delete, serves_attachments};

    #[tokio::test]
    async fn history_owner_transport_sends_the_selected_credential_without_following_redirects() {
        let redirected_calls = Arc::new(AtomicUsize::new(0));
        let destination_calls = Arc::clone(&redirected_calls);
        let (observed_sender, mut observed) = tokio::sync::mpsc::channel(1);
        let router = Router::new()
            .route(
                "/api/chat/conversation/messages",
                delete(move |request: Request<Body>| async move {
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(body, 1).await.unwrap();
                    observed_sender
                        .send((parts.method, parts.headers, body))
                        .await
                        .unwrap();
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(LOCATION, "/redirect-target")],
                    )
                }),
            )
            .route(
                "/redirect-target",
                any(move || async move {
                    destination_calls.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }),
            );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let relay = HubRelay::new(&origin, None).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await });

        let request = Request::builder()
            .method(Method::DELETE)
            .uri("/api/chat/conversation/messages")
            .body(Body::empty())
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            forward_history_delete(Some(&relay), request, || {
                let mut headers = HeaderMap::new();
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_static("Bearer fixture-owner"),
                );
                Ok(headers)
            }),
        )
        .await;
        server.abort();
        let _ = server.await;

        let response = result
            .expect("the loopback owner should respond promptly")
            .expect("the owner redirect should be returned to the caller");
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let (method, headers, body) = observed.try_recv().unwrap();
        assert_eq!(method, Method::DELETE);
        assert_eq!(headers[AUTHORIZATION], "Bearer fixture-owner");
        assert!(body.is_empty());
        assert_eq!(redirected_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn history_owner_transport_refuses_missing_origin_without_reading_credentials() {
        use std::cell::Cell;

        let read = Cell::new(false);
        let request = Request::builder()
            .method(Method::DELETE)
            .uri("/api/chat/conversation/messages")
            .body(Body::empty())
            .unwrap();
        let response = forward_history_delete(None, request, || {
            read.set(true);
            Ok(HeaderMap::new())
        })
        .await;

        assert!(matches!(response, Err(HistoryDeleteError::Unavailable)));
        assert!(!read.get());
    }

    #[test]
    fn only_a_native_projects_family_serves_attachments() {
        assert!(
            !serves_attachments(&BTreeMap::new()),
            "no route: the compiled default is Proxy"
        );
        for (backend, served) in [
            (RouteBackend::Proxy, false),
            (RouteBackend::Compare, false),
            (RouteBackend::Native, true),
        ] {
            let routes = BTreeMap::from([("projects".to_owned(), backend)]);
            assert_eq!(serves_attachments(&routes), served, "{backend:?}");
        }
    }
}
