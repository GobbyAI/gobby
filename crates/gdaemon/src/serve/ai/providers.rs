//! Dormant native selection of the providers family. Nothing publishes the shared
//! `ProviderHealthState` until CP-WAVE3-CUT binds the native chat runtime, so the
//! `providers` slot stays dormant and its requests reach Python until then.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_ai::{AiState, ProvidersFamily};
use gobby_chat::runtime_health::ProviderHealthState;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_core::route_family::RouteFamily;

use crate::front_door::FrontDoorState;
use crate::web_chat_health::WebChatHealthAdapter;

/// When `front_door.routes.providers` is Native, puts the providers family over the
/// web-chat health adapter in the `providers` slot. The adapter reads the shared AI
/// state and the shared `ProviderHealthState`; without either the slot stays dormant.
pub(super) fn select(
    families: &mut [&'static dyn RouteFamily<FrontDoorState>],
    extensions: &Extensions,
    routes: &BTreeMap<String, RouteBackend>,
) {
    if routes.get("providers") != Some(&RouteBackend::Native) {
        return;
    }
    let (Some(ai), Some(runtime)) = (
        extensions.get::<Arc<AiState>>(),
        extensions.get::<ProviderHealthState>(),
    ) else {
        tracing::warn!(
            target: super::super::TARGET,
            "gdaemon serve: front_door.routes.providers requests native, but no native chat runtime publishes provider health; proxying"
        );
        return;
    };
    let Some(slot) = families
        .iter_mut()
        .find(|family| family.name() == "providers")
    else {
        return;
    };
    let ai = Arc::clone(ai.as_ref());
    let health = Arc::new(WebChatHealthAdapter::new(runtime, Arc::clone(&ai)));
    *slot = Box::leak(Box::new(ProvidersFamily::with_services(health, ai)));
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::request::Parts;
    use axum::http::{Method, Request};
    use gobby_ai::AiState;
    use gobby_chat::runtime_health::ProviderHealthState;

    use super::*;
    use crate::front_door::registry::FAMILIES;
    use crate::serve::ai::DormantAiHost;

    fn get(path: &str) -> Parts {
        Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(())
            .expect("request")
            .into_parts()
            .0
    }

    fn extensions(runtime: bool) -> Extensions {
        let mut extensions = Extensions::new();
        let (_, config) = tokio::sync::watch::channel(None);
        extensions.insert(AiState::new(
            config,
            Arc::new(DormantAiHost),
            Arc::new(DormantAiHost),
        ));
        if runtime {
            extensions.insert_shared(Arc::new(ProviderHealthState::default()));
        }
        extensions
    }

    fn routes(backend: Option<RouteBackend>) -> BTreeMap<String, RouteBackend> {
        backend
            .map(|backend| ("providers".to_owned(), backend))
            .into_iter()
            .collect()
    }

    /// Whether the selected `providers` slot claims each providers route.
    fn claims(extensions: &Extensions, backend: Option<RouteBackend>) -> [bool; 3] {
        let mut families = FAMILIES.to_vec();
        select(&mut families, extensions, &routes(backend));
        let providers = families
            .iter()
            .find(|family| family.name() == "providers")
            .expect("providers slot");
        [
            "/api/providers",
            "/api/providers/models",
            "/api/providers/codex/usage",
        ]
        .map(|path| providers.claims(&get(path)))
    }

    #[test]
    fn native_with_shared_runtime_claims_the_providers_routes() {
        assert_eq!(
            claims(&extensions(true), Some(RouteBackend::Native)),
            [true; 3]
        );
    }

    #[test]
    fn native_without_shared_runtime_stays_dormant() {
        assert_eq!(
            claims(&extensions(false), Some(RouteBackend::Native)),
            [false; 3]
        );
    }

    #[test]
    fn proxy_compare_and_absent_backends_stay_dormant() {
        for backend in [None, Some(RouteBackend::Proxy), Some(RouteBackend::Compare)] {
            assert_eq!(
                claims(&extensions(true), backend),
                [false; 3],
                "{backend:?}"
            );
        }
    }
}
