use gobby_core::config::EmbeddingConfig;

use super::*;
use crate::{
    hook_handlers::test_support::with_hook_database, mcp::projection_inventory_fixture::Catalog,
};

#[test]
fn tool_rebuild_refuses_an_absent_or_superseded_worker_generation() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        let catalog = Catalog::new(Arc::clone(&pool))?;
        let guard = LegacyWriteGuard {
            pool: Arc::clone(&pool),
            qdrant: QdrantConfig {
                url: None,
                api_key: None,
            },
            revision: 0,
        };
        let rebuild = ToolCollectionRebuild::new(pool, Arc::clone(&catalog.tools), guard, 1);
        // No cache rows or internal tool points are seeded, so a complete empty
        // inventory requires no embedding or vector service calls.
        let config = EmbeddingConfig {
            api_base: String::new(),
            model: "fixture".into(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 1,
        };
        let unavailable = rebuild.rebuild(TOOL_COLLECTION, &config).await;
        let _first = catalog.attach(1, Default::default())?;
        let stale = rebuild.rebuild(TOOL_COLLECTION, &config);
        tokio::pin!(stale);
        tokio::select! {
            biased;
            result = &mut stale => panic!("rebuild returned before the cache read: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        let _next = catalog.attach(2, Default::default())?;
        let stale = stale.await;
        assert!(
            matches!(unavailable, Err(Error::Unavailable))
                && matches!(stale, Err(Error::Unavailable)),
            "missing and superseded workers must prevent rebuild, got missing={unavailable:?}, superseded={stale:?}"
        );
        rebuild.rebuild(TOOL_COLLECTION, &config).await?;
        Ok(())
    })
}
