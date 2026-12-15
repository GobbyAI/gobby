//! Caller and route selection for the node's dedicated history DELETE.

use std::net::IpAddr;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{CONNECTION, COOKIE, ORIGIN};
use axum::http::{HeaderMap, Method, Response, Uri};
use gobby_projects::files_owner::{FilesOwner, HOP_HEADER};

use crate::routes::{HistoryPath, remote_delete};

/// The exact request considered for forwarding after the daemon verifies its bearer.
pub struct NodeHistoryDelete<'a> {
    conversation: String,
    uri: &'a Uri,
    headers: &'a HeaderMap,
}

impl<'a> NodeHistoryDelete<'a> {
    pub(crate) fn candidate(peer: IpAddr, request: &'a Request) -> Option<Self> {
        if request.method() != Method::DELETE || !peer.to_canonical().is_loopback() {
            return None;
        }
        let headers = request.headers();
        // Other caller contexts keep the hub's admission path. The peer port is
        // front-door metadata and the hop marker is checked by the owner transport.
        if headers.contains_key(COOKIE)
            || headers.contains_key(ORIGIN)
            || headers.contains_key(CONNECTION)
            || headers.keys().any(|header| {
                let name = header.as_str();
                name.starts_with("x-gobby-") && !matches!(name, "x-gobby-peer-port" | HOP_HEADER)
            })
        {
            return None;
        }
        let uri = request.uri();
        let HistoryPath(conversation) = HistoryPath::of(request.method(), uri.path())?;
        Some(Self {
            conversation,
            uri,
            headers,
        })
    }

    /// Forward using the owner bound to the daemon's verified caller credential.
    pub async fn forward(self, owner: &dyn FilesOwner) -> Response<Body> {
        remote_delete(Some(owner), self.uri, self.headers, &self.conversation).await
    }
}
