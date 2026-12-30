//! Admitted node checkout reads. The hub supplies metadata and the node serves the bytes.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, Request, Response, StatusCode},
};
use gobby_core::{
    admission::{NodeAdmissionRequest, NodeCredential, NodeCredentialKind, Refusal},
    api_key_format,
    machine::read_machine_id_from_home,
};
use gobby_projects::{
    checkout_files::{NodeRead, node_checkout_missing},
    node_admission::{NodeOperation, check},
};

use crate::{
    nodes::{admission_api::HubAdmissionTransport, agents::checkouts::hold_registered_root},
    state::NodeServices,
};

use super::admission::cookie::{BROWSER_COOKIE_PREFIX, bearer_token, session_cookie, token_hash};

pub(super) async fn serve(
    node: Arc<NodeServices>,
    operation: &NodeOperation,
    request: Request<Body>,
) -> Response<Body> {
    let read = match NodeRead::parse(request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let inbound = read.inbound();
    let Some(credential) = credential(inbound.headers) else {
        return Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response();
    };
    let home = node.agents.home.clone();
    let machine_home = home.clone();
    let Ok(Ok(machine)) =
        tokio::task::spawn_blocking(move || read_machine_id_from_home(&machine_home)).await
    else {
        return Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("admission_unavailable"),
        )
        .into_response();
    };
    let question = NodeAdmissionRequest {
        credential,
        operation: operation.id.into(),
        project_id: read.project().into(),
    };
    let admitted = match check(
        &HubAdmissionTransport::new(node),
        &machine,
        &inbound,
        &question,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal.into_response(),
    };
    let (Some(binding), Ok(project)) =
        (admitted.checkout, admitted.project_id.parse::<uuid::Uuid>())
    else {
        return node_checkout_missing();
    };
    let Some(marker_limit) = binding.marker_limit() else {
        return node_checkout_missing();
    };
    let root = binding.root_path;
    let verified = tokio::task::spawn_blocking(move || {
        let held = hold_registered_root(&home, &root, project, marker_limit)?;
        Some((root, held))
    })
    .await;
    let Ok(Some((root, held))) = verified else {
        return node_checkout_missing();
    };
    tracing::debug!(target: "gobby.projects.checkout_read", "serving verified checkout content");
    read.serve(root, held).await
}

fn credential(headers: &HeaderMap) -> Option<NodeCredential> {
    let cookie = session_cookie(headers);
    if let Some(token) = cookie
        .as_ref()
        .filter(|token| token.starts_with(BROWSER_COOKIE_PREFIX))
    {
        return Some(NodeCredential {
            kind: NodeCredentialKind::BrowserTestingCookie,
            sha256: token_hash(token),
        });
    }
    if let Some(bearer) = bearer_token(headers) {
        let token = bearer?;
        return Some(NodeCredential {
            kind: NodeCredentialKind::ApiKey,
            sha256: api_key_format::hash(api_key_format::parse(&token)?),
        });
    }
    cookie.map(|token| NodeCredential {
        kind: NodeCredentialKind::SessionCookie,
        sha256: token_hash(&token),
    })
}
