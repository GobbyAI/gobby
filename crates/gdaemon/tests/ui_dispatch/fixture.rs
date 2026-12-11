use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::StartForm;
use gobby_daemon::ui_serving::{Surroundings, UiFamily};
use http_body_util::BodyExt;
use serde_json::json;

use crate::common;

pub(crate) struct Site(tempfile::TempDir);

impl Site {
    pub(crate) fn new() -> Self {
        let site = Self(tempfile::tempdir().expect("temporary UI home"));
        fs::create_dir(site.web()).expect("create web directory");
        fs::write(site.web().join("package.json"), "{}\n").expect("write package manifest");
        site
    }

    pub(crate) fn web(&self) -> PathBuf {
        self.0.path().join("web")
    }

    pub(crate) fn set_vite_port(&self, port: u16) {
        fs::write(
            self.0.path().join("bootstrap.yaml"),
            format!("ui_port: {port}\n"),
        )
        .expect("write isolated Vite port");
    }

    fn context(&self, mode: &str, form: StartForm, enabled: bool) -> FamilyContext {
        let values = json!({
            "ui.enabled": enabled,
            "ui.mode": mode,
            "ui.web_dir": self.web(),
        });
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(values.as_object().expect("UI config object").clone()),
        });
        let mut extensions = Extensions::new();
        extensions.insert(form);
        FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: self.0.path().to_owned(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        })
    }

    pub(crate) async fn state(
        &self,
        mode: &str,
        form: StartForm,
    ) -> (FrontDoorState, Arc<AtomicUsize>) {
        self.state_with_enabled(mode, form, true).await
    }

    pub(crate) async fn state_with_enabled(
        &self,
        mode: &str,
        form: StartForm,
        enabled: bool,
    ) -> (FrontDoorState, Arc<AtomicUsize>) {
        let (backend, dialed) =
            common::recording_listener("127.0.0.1:0".parse().expect("worker address")).await;
        let auth = Arc::new(
            AuthState::new("test-secret".into(), None, Default::default()).expect("auth state"),
        );
        let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
        state.client = proxy::client_for(form);
        state.context = Arc::new(self.context(mode, form, enabled));
        (state, dialed)
    }
}

pub(crate) async fn door(
    state: FrontDoorState,
    extra: &[&'static dyn RouteFamily<FrontDoorState>],
    ui_backend: RouteBackend,
) -> FrontDoor {
    // RouteTable retains static family references. Each test gets independent mount state.
    let ui: &'static UiFamily = Box::leak(Box::new(UiFamily::with(Surroundings {
        environment: Default::default(),
        cwd: None,
    })));
    if ui_backend != RouteBackend::Proxy {
        ui.start(&state.context).await.expect("start UI family");
    }
    let mut families: Vec<&'static dyn RouteFamily<FrontDoorState>> = vec![ui];
    families.extend_from_slice(extra);
    let routes = BTreeMap::from([(ui.name().to_owned(), ui_backend)]);
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

pub(crate) async fn send(door: &FrontDoor, request: Request<Body>) -> Answer {
    let response = door
        .handle(request, "127.0.0.1:43210".parse().expect("peer"), false)
        .await;
    let (parts, body) = response.into_parts();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.expect("read body").to_bytes(),
    }
}
