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

    use gobby_core::bootstrap::RouteBackend;

    use super::serves_attachments;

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
