//! UI ownership at the front door in both startup forms.

mod preflight {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::route_family::{
        Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
    };
    use gobby_daemon::auth_family::AUTH;
    use gobby_daemon::front_door::auth::AuthState;
    use gobby_daemon::front_door::health::BackendState;
    use gobby_daemon::front_door::proxy;
    use gobby_daemon::front_door::routes::RouteTable;
    use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
    use gobby_daemon::startup::StartForm;
    use http_body_util::BodyExt;

    use crate::common;

    const DECLINED: &str = "/fixture-ui/declined";
    const OWNED: &str = "/fixture-ui/owned";
    const UNPARSEABLE: &str = "GET POST";

    struct CatchAll;

    impl RouteFamily<FrontDoorState> for CatchAll {
        fn name(&self) -> &'static str {
            "preflight-fixture"
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }

        fn router(&self) -> Router<FrontDoorState> {
            Router::new()
        }

        fn route_claims(&self) -> &'static [RouteClaim] {
            &[RouteClaim {
                method: None,
                path: PathMatch::Any,
                gate: Gate::BeforeRefusal,
                credential: Credential::Unchecked,
                peer: PeerRule::Any,
                kind: Kind::Any,
            }]
        }

        fn claim_preflight(
            &self,
            _state: &FrontDoorState,
            _method: Option<&Method>,
            path: &str,
        ) -> bool {
            path == OWNED
        }
    }

    async fn answer(
        family: &'static dyn RouteFamily<FrontDoorState>,
        form: StartForm,
        path: &str,
        requested_method: &str,
    ) -> (StatusCode, String, usize) {
        let (backend, dialed) =
            common::recording_listener("127.0.0.1:0".parse().expect("worker address")).await;
        let auth = Arc::new(
            AuthState::new("boot-secret".into(), None, Default::default()).expect("auth state"),
        );
        let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
        state.client = proxy::client_for(form);
        let routes = BTreeMap::from([(family.name().into(), RouteBackend::Native)]);
        let table = RouteTable::new(&[family], &routes, &state);
        let door = FrontDoor::new(state, table);
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri(path)
            .header("origin", "http://localhost:3000")
            .header("access-control-request-method", requested_method)
            .body(Body::empty())
            .expect("preflight request");
        let response = door
            .handle(request, "127.0.0.1:43210".parse().expect("peer"), false)
            .await;
        let (parts, body) = response.into_parts();
        let body = body.collect().await.expect("preflight body").to_bytes();
        (
            parts.status,
            String::from_utf8(body.to_vec()).expect("plain text body"),
            dialed.load(Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn declined_path_preflight_reaches_python() {
        assert_eq!(
            answer(&CatchAll, StartForm::Worker, DECLINED, "GET").await,
            (StatusCode::OK, "recorded".into(), 1),
        );
    }

    #[tokio::test]
    async fn none_method_any_row_consults_family() {
        assert_eq!(
            answer(&CatchAll, StartForm::Worker, DECLINED, UNPARSEABLE).await,
            (StatusCode::OK, "recorded".into(), 1),
        );
        assert_eq!(
            answer(&CatchAll, StartForm::Worker, OWNED, UNPARSEABLE).await,
            (StatusCode::BAD_REQUEST, "Disallowed CORS method".into(), 0),
        );
    }

    #[tokio::test]
    async fn existing_family_preflight_unchanged() {
        assert_eq!(
            answer(&AUTH, StartForm::Worker, "/api/auth/status", "GET").await,
            (StatusCode::OK, "OK".into(), 0),
        );
    }

    #[tokio::test]
    async fn no_worker_answers_declined_plain_preflights() {
        assert_eq!(
            answer(&CatchAll, StartForm::NoWorker, DECLINED, "GET").await,
            (StatusCode::OK, "OK".into(), 0),
        );
        assert_eq!(
            answer(&CatchAll, StartForm::NoWorker, DECLINED, UNPARSEABLE).await,
            (StatusCode::BAD_REQUEST, "Disallowed CORS method".into(), 0),
        );
    }
}
