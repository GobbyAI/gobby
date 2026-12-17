use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::post;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::DomainErrorClass;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Reply, decode, detail, domain, json_response};
use crate::install::{InstallFailure, InstallFixture, InstallSource};

const IMPORT: &str = "/api/skills/import";
const HUB_INSTALL: &str = "/api/skills/hubs/install";

pub(crate) fn claims(method: &Method, path: &str) -> bool {
    method == Method::POST && matches!(path, IMPORT | HUB_INSTALL)
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(install: Arc<InstallFixture>) -> Router<S> {
    Router::new()
        .route(IMPORT, post(serve))
        .route(HUB_INSTALL, post(serve))
        .with_state(install)
}

async fn serve(State(install): State<Arc<InstallFixture>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    match admission::of(&parts) {
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass,
        ) => {}
        Admission::Admitted(Caller::BrowserConfined(_)) => {
            return Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
                .into_response();
        }
        Admission::Admitted(_) => return Refusal::new(StatusCode::FORBIDDEN, None).into_response(),
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
    }
    let result = match parts.uri.path() {
        IMPORT => import(&install, body).await,
        HUB_INSTALL => install_from_hub(&install, body).await,
        _ => return Refusal::not_found().into_response(),
    };
    match result {
        Ok(value) => json_response(StatusCode::OK, value),
        Err((status, value)) => json_response(status, value),
    }
}

#[derive(Deserialize)]
struct ImportArgs {
    source: String,
    project_id: Option<Uuid>,
}

async fn import(install: &InstallFixture, body: Body) -> Reply<Value> {
    let args: ImportArgs = decode(body, &["source"]).await?;
    let source = args.source.trim();
    if source.is_empty() {
        return Err(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Source is required",
        ));
    }
    let snapshots = install
        .acquire(InstallSource::Import(source.to_owned()), args.project_id)
        .await
        .map_err(install_error)?;
    let mut skills = Vec::new();
    let mut errors = Vec::new();
    for snapshot in snapshots {
        let name = snapshot.skill.name.clone();
        match install.publish(snapshot, args.project_id).await {
            Ok(receipt) => skills.push(receipt.record),
            Err(InstallFailure::Publish(DomainErrorClass::Conflict)) => {
                errors.push(json!({"name":name,"code":"duplicate","status":409,"detail":"Skill already exists"}));
            }
            Err(InstallFailure::Publish(DomainErrorClass::Validation)) => {
                errors.push(json!({"name":name,"code":"validation_error","status":422,"detail":"Invalid skill snapshot"}));
            }
            Err(error) => return Err(install_error(error)),
        }
    }
    Ok(json!({"imported":skills.len(),"skills":skills,"errors":errors}))
}

#[derive(Deserialize)]
struct HubArgs {
    hub_name: String,
    slug: String,
    version: Option<String>,
    project_id: Option<Uuid>,
}

async fn install_from_hub(install: &InstallFixture, body: Body) -> Reply<Value> {
    let args: HubArgs = decode(body, &["hub_name", "slug"]).await?;
    if args.hub_name.trim().is_empty() || args.slug.trim().is_empty() {
        return Err(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Hub name and slug are required",
        ));
    }
    let source = InstallSource::Hub {
        hub_name: args.hub_name,
        slug: args.slug,
        version: args.version,
    };
    let snapshot =
        install
            .acquire_one(source, args.project_id)
            .await
            .map_err(|error| match error {
                InstallFailure::Acquire(
                    DomainErrorClass::Unavailable | DomainErrorClass::Capacity,
                ) => detail(
                    StatusCode::BAD_GATEWAY,
                    "Download failed: skill source unavailable",
                ),
                error => install_error(error),
            })?;
    let receipt = install
        .publish(snapshot, args.project_id)
        .await
        .map_err(install_error)?;
    Ok(json!({"installed":true,"skill":receipt.record}))
}

fn install_error(error: InstallFailure) -> (StatusCode, Value) {
    domain(error.public_error())
}
