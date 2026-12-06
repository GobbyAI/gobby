use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode, header};
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::json;

use crate::front_door::{request_path, ws};
use crate::startup::StartForm;

use super::config::{EffectiveUiMode, UiMode, UiSettings};
use super::web_dir::{WebDirSearch, package_from_env};
use super::{Surroundings, dev_proxy, hmr, static_files};

const ASSETS: &str = "/assets/";
const HMR: &str = "/__vite_hmr";
const DEV_ALLOW: &str = "GET, HEAD, POST, PUT, PATCH, DELETE";

pub(super) static CLAIMS: &[RouteClaim] = &[
    row(PathMatch::Any, Kind::Any),
    row(PathMatch::RawPrefix(ASSETS), Kind::Any),
    row(PathMatch::Segment(HMR), Kind::UpgradeOnly),
];

const fn row(path: PathMatch, kind: Kind) -> RouteClaim {
    RouteClaim {
        method: None,
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

enum Mode {
    Dev(u16),
    Production { dist: PathBuf, assets: bool },
}

pub(super) struct Mount {
    mode: Mode,
    form: StartForm,
}

impl Mount {
    pub(super) fn resolve(
        settings: &UiSettings,
        surroundings: &Surroundings,
        form: StartForm,
        port: u16,
    ) -> Option<Self> {
        let package = package_from_env(&surroundings.environment);
        let search = WebDirSearch {
            configured: settings.web_dir.as_deref(),
            source_required: true,
            cwd: surroundings.cwd.as_deref(),
            package: package.as_deref(),
            environment: &surroundings.environment,
        };
        let source = (settings.mode == UiMode::Auto)
            .then(|| search.find())
            .flatten();
        let mode = match settings.mode.effective(source.as_deref()) {
            EffectiveUiMode::Dev => Mode::Dev(port),
            EffectiveUiMode::Production => {
                let web = WebDirSearch {
                    source_required: false,
                    ..search
                }
                .find()?;
                let dist = web.join("dist");
                if !dist.is_dir() || !dist.join("index.html").is_file() {
                    return None;
                }
                let assets = dist.join("assets").is_dir();
                Mode::Production { dist, assets }
            }
        };
        Some(Self { mode, form })
    }

    pub(super) fn owns_preflight(&self, method: Option<&Method>, path: &str) -> bool {
        if daemon_owned(path) {
            return false;
        }
        match self.mode {
            Mode::Dev(_) => method.is_some_and(dev_method),
            Mode::Production { assets, .. } if path.starts_with(ASSETS) => assets,
            Mode::Production { .. } => method == Some(&Method::GET),
        }
    }

    pub(super) async fn serve(
        &self,
        request: Request<Body>,
    ) -> Result<Request<Body>, Response<Body>> {
        let path = request_path::of(&request);
        let owned = daemon_owned(&path);
        if owned && self.form == StartForm::Worker {
            return Ok(request);
        }

        let method = request.method();
        let upgrade = ws::is_upgrade(request.headers());
        let hmr = upgrade
            && (path == HMR
                || path
                    .strip_prefix(HMR)
                    .is_some_and(|rest| rest.starts_with('/')));
        Err(match &self.mode {
            Mode::Dev(port) if hmr => hmr::proxy(request, *port).await,
            Mode::Dev(port) if dev_method(method) && !upgrade && !owned => {
                dev_proxy::proxy(request, *port).await
            }
            Mode::Dev(_) if upgrade => return Ok(request),
            Mode::Dev(_) if owned && dev_method(method) => not_found(method),
            Mode::Dev(_) => method_not_allowed(method, DEV_ALLOW),
            Mode::Production { .. } if upgrade => return Ok(request),
            Mode::Production { dist, assets: true } if path.starts_with(ASSETS) => {
                if matches!(*method, Method::GET | Method::HEAD) {
                    static_files::asset(
                        method,
                        request.headers(),
                        &dist.join("assets"),
                        &path[ASSETS.len()..],
                    )
                    .await
                } else {
                    method_not_allowed(method, "GET, HEAD")
                }
            }
            Mode::Production { dist, .. } if method == Method::GET && !owned => {
                static_files::spa(
                    request.headers(),
                    dist,
                    path.strip_prefix('/').unwrap_or(&path),
                )
                .await
            }
            Mode::Production { .. } if method == Method::GET => not_found(method),
            Mode::Production { .. } => method_not_allowed(method, "GET"),
        })
    }
}

fn dev_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

pub(super) fn daemon_owned(path: &str) -> bool {
    let path = path.strip_prefix('/').unwrap_or(path);
    let first = path.split('/').next().unwrap_or_default();
    matches!(
        first,
        "__gobby__"
            | "admin"
            | "api"
            | "health"
            | "mcp"
            | "memories"
            | "sessions"
            | "skills"
            | "tasks"
            | "ws"
    )
}

pub(super) fn not_found(method: &Method) -> Response<Body> {
    json_error(method, StatusCode::NOT_FOUND, "Not Found")
}

fn method_not_allowed(method: &Method, allow: &'static str) -> Response<Body> {
    let mut response = json_error(method, StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(allow));
    response
}

pub(super) fn json_error(
    method: &Method,
    status: StatusCode,
    detail: &'static str,
) -> Response<Body> {
    let message = json!({"detail": detail}).to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, message.len())
        .body(if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(message)
        })
        .expect("static JSON response headers")
}
