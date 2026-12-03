//! The node's hub as the files owner the Projects family relays attachments to.

use axum::body::Body;
use axum::http::{Request, Response};
use gobby_core::route_family::BoxFut;
use gobby_projects::files_owner::FilesOwner;

use super::relay::HubRelay;

impl FilesOwner for HubRelay {
    fn forward(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        Box::pin(HubRelay::forward(self, request))
    }
}
