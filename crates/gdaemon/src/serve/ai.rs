//! The shared AI state slot for a daemon that owns a serve pool.

use std::path::Path;
use std::sync::Arc;

use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;

use crate::family_start::{ActiveConfigSource, ConfigEpochSource};

pub(super) fn install(
    _extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
) -> Arc<dyn ConfigEpochSource> {
    Arc::new(ActiveConfigSource {
        pool: Arc::clone(pool),
        token: gobby_core::grant::deployment_token(home),
    })
}

#[cfg(test)]
mod tests {
    use axum::http::Request;
    use gobby_ai::AiState;
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};

    use super::*;
    use crate::front_door::registry::{FAMILIES, activation_plan};

    #[tokio::test]
    async fn serve_context_exposes_shared_ai_without_claiming_generation() {
        let home = tempfile::tempdir().expect("temporary daemon home");
        let pool = Arc::new(
            crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
                .expect("unopened serve pool"),
        );
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        let _source = install(&mut extensions, &pool, home.path());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });

        let ai = ctx
            .extension::<Arc<AiState>>()
            .expect("the serve context exposes shared AI state");
        let second = ctx
            .extension::<Arc<AiState>>()
            .expect("another consumer sees the same state");
        assert!(Arc::ptr_eq(ai.as_ref(), second.as_ref()));
        assert!(ai.config().is_none(), "config starts unpublished");

        let plan = activation_plan(FAMILIES, &Default::default());
        let ai = plan
            .iter()
            .find(|entry| entry.family.name() == "ai")
            .expect("the dormant family is registered");
        assert_eq!(ai.backend, RouteBackend::Proxy);
        let (request, _) = Request::post("/api/llm/generate")
            .body(())
            .expect("synthetic generation request")
            .into_parts();
        assert!(!ai.family.claims(&request));
    }
}
