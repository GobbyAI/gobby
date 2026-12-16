use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gobby_ai::providers::capabilities::collectors::{
    CapabilityCollector, CapabilityModel, CollectorFailure, CollectorRegistry, SourceSpec,
};
use gobby_ai::providers::capabilities::{
    CapabilityCoordinator, CatalogAuthority, CatalogMatchKind, ProviderCatalogReadError,
    ReasoningSupport, read_provider_catalog,
};
use gobby_core::route_family::BoxFut;
use serde_json::json;

use super::{
    FixtureHost, HealthyFixture, catalog, catalog_provider, catalog_store, state_with_store,
};

const CATALOG_FIXTURE: &str = "
    INSERT INTO provider_model_capabilities (
        provider, canonical_model, display_name, aliases, available, hidden, is_default,
        reasoning, supported_efforts, default_effort, generation, provenance
    ) VALUES
        ('codex', 'primary', 'Primary', '[\"shared\"]', false, true, true,
         'known', '[\"low\", \"high\"]', 'high', 3, '{}'),
        ('codex', 'shared', 'Secondary', '[]', true, false, false,
         'unknown', NULL, NULL, 3, '{}'),
        ('codex', 'empty-efforts', 'Empty', '[]', true, false, false,
         'unsupported', '[]', NULL, 3, '{}'),
        ('droid', 'local', 'Local', '[]', true, false, true,
         'unknown', NULL, NULL, 4, '{}');
    INSERT INTO provider_capability_refresh_state (
        provider, source_key, required, generation, state
    ) VALUES
        ('codex', 'fixture-catalog', true, 3, 'stale'),
        ('codex', 'fixture-extra', false, 3, 'error'),
        ('claude', 'fixture-catalog', true, 5, 'ok'),
        ('claude', 'fixture-extra', false, 5, 'error');
";

#[tokio::test]
async fn absent_provider_catalog_has_no_snapshot() {
    let (_database, store) = catalog_store(CATALOG_FIXTURE)
        .await
        .expect("isolated hub required");
    let snapshot = read_provider_catalog(&store.pool, "agy").await.unwrap();
    assert!(snapshot.is_none());
}

#[tokio::test]
async fn seed_catalog_keeps_exact_matches_and_optional_effort_facts() {
    let (_database, store) = catalog_store(CATALOG_FIXTURE)
        .await
        .expect("isolated hub required");
    let snapshot = read_provider_catalog(&store.pool, "codex").await.unwrap();
    assert_eq!(
        snapshot
            .as_ref()
            .map(|state| (state.generation, state.authority)),
        Some((3, CatalogAuthority::NonAuthoritative)),
    );
    let snapshot = snapshot.unwrap();

    let direct = snapshot.find_model("primary").unwrap();
    assert_eq!(direct.kind, CatalogMatchKind::Canonical);
    let alias = snapshot.find_model("shared").unwrap();
    assert_eq!(alias.kind, CatalogMatchKind::Alias);
    assert_eq!(alias.model.canonical_model, "primary");
    assert!(!alias.model.available);
    assert!(matches!(alias.model.reasoning, ReasoningSupport::Known));
    assert_eq!(
        alias.model.supported_efforts.as_deref(),
        Some(["low".to_owned(), "high".to_owned()].as_slice()),
    );
    assert_eq!(alias.model.default_effort.as_deref(), Some("high"));
    assert!(snapshot.find_model("PRIMARY").is_none());

    let empty = snapshot.find_model("empty-efforts").unwrap();
    assert!(matches!(
        empty.model.reasoning,
        ReasoningSupport::Unsupported
    ));
    assert!(
        empty
            .model
            .supported_efforts
            .as_ref()
            .is_some_and(Vec::is_empty)
    );
    assert!(snapshot.find_model("local").is_none());
}

#[tokio::test]
async fn no_sources_or_one_success_make_present_catalog_authoritative() {
    let (_database, store) = catalog_store(CATALOG_FIXTURE)
        .await
        .expect("isolated hub required");
    for (provider, generation) in [("droid", 4), ("claude", 5)] {
        let snapshot = read_provider_catalog(&store.pool, provider).await.unwrap();
        assert_eq!(
            snapshot
                .as_ref()
                .map(|state| (state.generation, state.authority)),
            Some((generation, CatalogAuthority::Authoritative)),
            "{provider}",
        );
        if provider == "droid" {
            let snapshot = snapshot.unwrap();
            let model = snapshot.find_model("local").unwrap().model;
            assert!(model.available);
            assert!(matches!(model.reasoning, ReasoningSupport::Unknown));
            assert!(model.supported_efforts.is_none());
        }
    }
}

#[tokio::test]
async fn invalid_persisted_catalog_is_a_read_error() {
    let (_database, store) = catalog_store(
        "
        INSERT INTO provider_model_capabilities (
            provider, canonical_model, display_name, aliases, generation, provenance
        ) VALUES ('codex', 'bad', 'Bad', '{}', 1, '{}');
    ",
    )
    .await
    .expect("isolated hub required");
    assert_eq!(
        read_provider_catalog(&store.pool, "codex")
            .await
            .unwrap_err(),
        ProviderCatalogReadError::InvalidSnapshot,
    );
}

#[tokio::test]
async fn http_catalog_keeps_visible_models_with_a_malformed_hidden_row() {
    let (_database, store) = catalog_store(
        "
        INSERT INTO provider_model_capabilities (
            provider, canonical_model, display_name, aliases, hidden, generation, provenance
        ) VALUES
            ('codex', 'visible', 'Visible', '[\"alternate\"]', FALSE, 7, '{}'),
            ('codex', 'hidden', 'Hidden', '{}', TRUE, 8, '{}');
    ",
    )
    .await
    .expect("isolated hub required");
    let ai = state_with_store(
        json!({}),
        Arc::new(FixtureHost::default()),
        Some(store.clone()),
    );
    let body = catalog(ai, HealthyFixture).await;
    let codex = catalog_provider(&body, "codex");
    let models = codex["models"].as_array().expect("catalog model list");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["canonical_model"], "visible");
    assert_eq!(models[0]["aliases"], json!(["alternate"]));
    assert_eq!(codex["refresh"]["generation"], 8);
    assert_eq!(
        read_provider_catalog(&store.pool, "codex")
            .await
            .unwrap_err(),
        ProviderCatalogReadError::InvalidSnapshot,
    );
}

struct FixtureCatalog;

impl CapabilityCollector for FixtureCatalog {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![SourceSpec {
            key: "fixture-catalog".into(),
            url: None,
            required: true,
        }]
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        Box::pin(async { Ok(vec![CapabilityModel::new("fresh".into(), "Fresh".into())]) })
    }
}

#[tokio::test]
async fn catalog_reread_observes_the_new_generation_after_collection() {
    let (_database, store) = catalog_store(CATALOG_FIXTURE)
        .await
        .expect("isolated hub required");
    let before = read_provider_catalog(&store.pool, "codex").await.unwrap();
    let collectors = CollectorRegistry::from([(
        "codex".into(),
        Arc::new(FixtureCatalog) as Arc<dyn CapabilityCollector>,
    )]);
    let coordinator = CapabilityCoordinator::new(
        store.pool.clone(),
        collectors,
        Arc::new(Utc::now),
        Arc::new(|| Duration::ZERO),
        None,
    );
    assert!(coordinator.refresh_provider("codex").await);

    let after = read_provider_catalog(&store.pool, "codex").await.unwrap();
    assert_eq!(
        after
            .as_ref()
            .map(|state| (state.generation, state.authority)),
        Some((4, CatalogAuthority::Authoritative)),
    );
    assert!(before.unwrap().find_model("fresh").is_none());
    let after = after.unwrap();
    assert!(after.find_model("primary").is_none());
    assert_eq!(
        after.find_model("fresh").unwrap().kind,
        CatalogMatchKind::Canonical
    );
}
