//! The node's hub as the files owner the Projects family relays attachments to.

use axum::body::Body;
#[cfg(unix)]
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, Response};
use gobby_core::local_token::read_daemon_auth_headers;
use gobby_core::route_family::BoxFut;
use gobby_projects::files_owner::{FilesOwner, HistoryDeleteError, PreparedHistoryDelete};

#[cfg(unix)]
use super::admission::{browser::constant_time_eq, local::presents_machine_bearer};
use super::relay::HubRelay;

async fn history_credentials(relay: &HubRelay) -> Result<HeaderMap, HistoryDeleteError> {
    let path = relay
        .history_bootstrap()
        .ok_or(HistoryDeleteError::Unavailable)?
        .to_path_buf();
    let values = tokio::task::spawn_blocking(move || read_daemon_auth_headers(&path))
        .await
        .map_err(|_| HistoryDeleteError::Unavailable)?
        .map_err(|_| HistoryDeleteError::Unavailable)?;
    let mut headers = HeaderMap::new();
    for (name, value) in values {
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| HistoryDeleteError::Unavailable)?;
        let mut value =
            HeaderValue::from_str(&value).map_err(|_| HistoryDeleteError::Unavailable)?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

async fn forward_history_delete(
    owner: Option<&HubRelay>,
    mut request: Request<Body>,
    read_credentials: impl AsyncFnOnce() -> Result<HeaderMap, HistoryDeleteError>,
) -> Result<Response<Body>, HistoryDeleteError> {
    let owner = owner
        .filter(|owner| owner.has_history_origin())
        .ok_or(HistoryDeleteError::Unavailable)?;
    request.headers_mut().extend(read_credentials().await?);
    owner.send_history_delete(request).await
}

impl FilesOwner for HubRelay {
    fn forward(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        Box::pin(HubRelay::forward(self, request))
    }

    fn forward_history_delete(
        &self,
        request: PreparedHistoryDelete,
    ) -> BoxFut<'_, Result<Response<Body>, HistoryDeleteError>> {
        Box::pin(forward_history_delete(
            Some(self),
            request.into_request(),
            async || history_credentials(self).await,
        ))
    }
}

/// The selected owner headers for a history request with a verified machine bearer.
#[cfg(unix)]
pub(super) struct VerifiedHistoryOwner<'a> {
    relay: &'a HubRelay,
    credentials: HeaderMap,
}

#[cfg(unix)]
impl<'a> VerifiedHistoryOwner<'a> {
    pub(super) async fn verify(relay: &'a HubRelay, inbound: &HeaderMap) -> Option<Self> {
        let authorization = inbound.get_all(AUTHORIZATION);
        let mut authorization = authorization.iter();
        let presented = authorization.next()?;
        let path = relay.history_bootstrap()?;
        if authorization.next().is_some()
            || !relay.has_history_origin()
            || !presents_machine_bearer(path, inbound).await
        {
            return None;
        }
        let credentials = history_credentials(relay).await.ok()?;
        let selected = credentials.get(AUTHORIZATION)?;
        if credentials.len() != 1 || !constant_time_eq(presented.as_bytes(), selected.as_bytes()) {
            return None;
        }
        Some(Self { relay, credentials })
    }
}

#[cfg(unix)]
impl FilesOwner for VerifiedHistoryOwner<'_> {
    fn forward(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        Box::pin(self.relay.forward(request))
    }

    fn forward_history_delete(
        &self,
        request: PreparedHistoryDelete,
    ) -> BoxFut<'_, Result<Response<Body>, HistoryDeleteError>> {
        Box::pin(forward_history_delete(
            Some(self.relay),
            request.into_request(),
            async || Ok(self.credentials.clone()),
        ))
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
            forward_history_delete(Some(&relay), request, async || {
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
        let response = forward_history_delete(None, request, async || {
            read.set(true);
            Ok(HeaderMap::new())
        })
        .await;

        assert!(matches!(response, Err(HistoryDeleteError::Unavailable)));
        assert!(!read.get());
    }

    #[tokio::test]
    async fn history_owner_transport_refuses_non_loopback_http_before_reading_credentials() {
        use std::cell::Cell;

        for origin in ["http://192.0.2.10:9", "http://hub.example.invalid:9"] {
            let relay = HubRelay::new(origin, None).unwrap();
            let credential_read = Cell::new(false);
            let request = Request::builder()
                .method(Method::DELETE)
                .uri("/api/chat/conversation/messages")
                .body(Body::empty())
                .unwrap();
            let result = forward_history_delete(Some(&relay), request, async || {
                credential_read.set(true);
                Err(HistoryDeleteError::Unavailable)
            })
            .await;

            assert!(matches!(result, Err(HistoryDeleteError::Unavailable)));
            assert!(!credential_read.get(), "credential lookup for {origin}");
        }
    }

    #[tokio::test]
    async fn history_owner_transport_accepts_pinned_https_and_numeric_loopback_http() {
        let hostname = "hub.example.invalid";
        let cert = rcgen::generate_simple_self_signed(vec![hostname.to_owned()]).unwrap();
        let pem = cert.cert.pem();
        for (origin, pinned_pem) in [
            ("https://hub.example.invalid:9", Some(pem.as_bytes())),
            ("http://127.0.0.1:9", None),
            ("http://[::1]:9", None),
        ] {
            let relay = HubRelay::new(origin, pinned_pem).unwrap();
            let request = Request::builder()
                .method(Method::DELETE)
                .uri("/api/chat/conversation/messages")
                .body(Body::empty())
                .unwrap();
            let result = forward_history_delete(Some(&relay), request, async || {
                Err(HistoryDeleteError::Transport)
            })
            .await;

            assert!(
                matches!(result, Err(HistoryDeleteError::Transport)),
                "{origin}"
            );
        }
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
