use std::path::PathBuf;

use gobby_core::family::{ContextParts, Extensions, config_channel};

use super::*;
use crate::{
    hook_handlers::test_support::with_hook_database, mcp::projection_inventory_fixture::Catalog,
};

#[test]
fn visible_servers_refuses_an_absent_or_superseded_worker_generation() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        let catalog = Catalog::new(Arc::clone(&pool))?;
        let slot = NativeToolsSlot::default();
        slot.fill(&catalog.tools);
        let mut extensions = Extensions::new();
        extensions.insert(slot);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: PathBuf::new(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let project = Uuid::new_v4();
        let unavailable = visible_servers(&context, project).await;
        let search = read(&context, project, Operation::Search, "probe", &json!({})).await;
        let _first = catalog.attach(
            1,
            BTreeMap::from([("fixture-prior".into(), Default::default())]),
        )?;
        let stale = visible_servers(&context, project);
        tokio::pin!(stale);
        tokio::select! {
            biased;
            result = &mut stale => panic!("discovery returned before the registry read: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        let _next = catalog.attach(
            2,
            BTreeMap::from([("fixture-current".into(), Default::default())]),
        )?;
        let stale = stale.await;
        let current = visible_servers(&context, project).await;
        assert!(
            unavailable.is_none() && stale.is_none(),
            "missing and superseded workers must prevent discovery, got missing={unavailable:?}, superseded={stale:?}"
        );
        assert_eq!(search["success"], false, "{search}");
        let current = current.expect("the replacement supplies a fresh catalog");
        assert_eq!(
            current.get("fixture-current").map(String::as_str),
            Some("fixture-current")
        );
        assert!(!current.contains_key("fixture-prior"));
        Ok(())
    })
}
