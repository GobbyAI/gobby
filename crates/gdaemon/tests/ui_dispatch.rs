//! UI ownership at the front door in both startup forms.

#[path = "ui_dispatch/class_b.rs"]
mod class_b;
#[path = "ui_dispatch/fixture.rs"]
pub(crate) mod fixture;
#[path = "ui_dispatch/production.rs"]
mod production;
#[path = "ui_dispatch/scope.rs"]
mod scope;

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

    const CATCH_ALL_CLAIM: RouteClaim = RouteClaim {
        method: None,
        path: PathMatch::Any,
        gate: Gate::BeforeRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    };

    static CATCH_ALL: Candidate = Candidate {
        name: "preflight-fixture",
        claims: &[CATCH_ALL_CLAIM],
        owned: Some(OWNED),
    };

    static SPECIFIC: Candidate = Candidate {
        name: "specific-preflight-fixture",
        claims: &[RouteClaim {
            path: PathMatch::Exact(OWNED),
            ..CATCH_ALL_CLAIM
        }],
        owned: None,
    };

    struct Candidate {
        name: &'static str,
        claims: &'static [RouteClaim],
        owned: Option<&'static str>,
    }

    impl RouteFamily<FrontDoorState> for Candidate {
        fn name(&self) -> &'static str {
            self.name
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }

        fn router(&self) -> Router<FrontDoorState> {
            Router::new()
        }

        fn route_claims(&self) -> &'static [RouteClaim] {
            self.claims
        }

        fn claim_preflight(
            &self,
            _state: &FrontDoorState,
            _method: Option<&Method>,
            path: &str,
        ) -> bool {
            self.owned == Some(path)
        }
    }

    async fn answer(
        families: &[&'static dyn RouteFamily<FrontDoorState>],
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
        let routes: BTreeMap<_, _> = families
            .iter()
            .map(|family| (family.name().into(), RouteBackend::Native))
            .collect();
        let table = RouteTable::new(families, &routes, &state);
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
            answer(&[&CATCH_ALL], StartForm::Worker, DECLINED, "GET").await,
            (StatusCode::OK, "recorded".into(), 1),
        );
    }

    #[tokio::test]
    async fn none_method_any_row_consults_family() {
        assert_eq!(
            answer(&[&CATCH_ALL], StartForm::Worker, DECLINED, UNPARSEABLE).await,
            (StatusCode::OK, "recorded".into(), 1),
        );
        assert_eq!(
            answer(&[&CATCH_ALL], StartForm::Worker, OWNED, UNPARSEABLE).await,
            (StatusCode::BAD_REQUEST, "Disallowed CORS method".into(), 0),
        );
    }

    #[tokio::test]
    async fn a_declining_winner_does_not_promote_a_less_specific_claim() {
        let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [&CATCH_ALL, &SPECIFIC];
        let parsed = answer(&families, StartForm::Worker, OWNED, "GET").await;
        let unparseable = answer(&families, StartForm::Worker, OWNED, UNPARSEABLE).await;
        let forwarded = (StatusCode::OK, "recorded".to_owned(), 1);
        assert_eq!([parsed, unparseable], [forwarded.clone(), forwarded]);
    }

    #[tokio::test]
    async fn existing_family_preflight_unchanged() {
        assert_eq!(
            answer(&[&AUTH], StartForm::Worker, "/api/auth/status", "GET").await,
            (StatusCode::OK, "OK".into(), 0),
        );
    }

    #[tokio::test]
    async fn no_worker_answers_declined_plain_preflights() {
        assert_eq!(
            answer(&[&CATCH_ALL], StartForm::NoWorker, DECLINED, "GET").await,
            (StatusCode::OK, "OK".into(), 0),
        );
        assert_eq!(
            answer(&[&CATCH_ALL], StartForm::NoWorker, DECLINED, UNPARSEABLE).await,
            (StatusCode::BAD_REQUEST, "Disallowed CORS method".into(), 0),
        );
    }
}
