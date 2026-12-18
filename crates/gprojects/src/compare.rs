//! Read-only checks of results from the proxied write leg.

use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use gobby_core::admission::{Admission, Caller, of};
use gobby_core::route_family::ProxiedCheck;

use crate::{ProjectServices, attachments, files_owner::AttachmentRoute, projects, user_document};

pub(crate) async fn check_proxied(
    services: Option<&ProjectServices>,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let Admission::Admitted(caller) = of(parts) else {
        return ProxiedCheck::Skipped;
    };
    let Some(services) = services.filter(|_| !matches!(caller, Caller::BrowserConfined(_))) else {
        return ProxiedCheck::Skipped;
    };
    let path = parts.uri.path();
    if parts.method == Method::PUT && matches!(path, user_document::PATH | user_document::HUB_PATH)
    {
        return user_document::check_put(services, &parts.headers, request, status, response).await;
    }
    if AttachmentRoute::of(&parts.method, path) == Some(AttachmentRoute::Delete) {
        return attachments::check_delete(services, path, status, response).await;
    }
    if parts.method == Method::DELETE {
        return projects::check_soft_delete_proxied(services, parts, status, response).await;
    }
    if parts.method == Method::POST {
        if path == attachments::PATH {
            return attachments::check_upload(services, parts, status, response).await;
        }
        #[cfg(unix)]
        if path == crate::checkout_write::PATH {
            return crate::checkout_write::check_proxied(
                services, parts, request, status, response,
            )
            .await;
        }
        #[cfg(unix)]
        if let Some(project) = projects::verification_route::project_in_path(path) {
            return projects::verification_route::check_proxied(
                services, request, project, status, response,
            )
            .await;
        }
        if let Some(project) = projects::purge::project_in_path(path) {
            return projects::purge::check_proxied(services, parts, project, status, response)
                .await;
        }
        return projects::check_checkout_proxied(services, parts, request, status, response).await;
    }
    if matches!(parts.method, Method::PUT | Method::PATCH) {
        return projects::check_update_proxied(services, parts, request, status, response).await;
    }
    ProxiedCheck::Skipped
}
