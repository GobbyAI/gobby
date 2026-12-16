use anyhow::{Result, ensure};
use gobby_agents::spawn_capability_facts::read_spawn_catalog_facts;
use gobby_agents::spawn_model_compatibility::TargetCatalogMatch;
use gobby_ai::providers::capabilities::{CatalogMatchKind, ReasoningSupport};

#[path = "support/activation_db.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only the isolated database fixture"
)]
mod activation_db;

use activation_db::{batch, with_db};

const CATALOG_FIXTURE: &str = r#"
    INSERT INTO provider_model_capabilities (
        provider, canonical_model, display_name, aliases, available, hidden, is_default,
        reasoning, supported_efforts, default_effort, generation, provenance
    ) VALUES
        ('codex', 'fixture-model', 'Fixture', '["fixture-alias"]', false, true, true,
         'known', '["low", "high"]', 'high', 3, '{}'),
        ('droid', 'peer-model', 'Peer', '["fixture-alias"]', true, false, true,
         'unknown', NULL, NULL, 4, '{}'),
        ('droid', 'empty-efforts', 'Empty efforts', '[]', true, false, false,
         'unsupported', '[]', NULL, 4, '{}');
    INSERT INTO provider_capability_refresh_state
        (provider, source_key, required, generation, state)
    VALUES
        ('codex', 'fixture-catalog', true, 3, 'stale'),
        ('claude', 'fixture-catalog', true, 5, 'ok');
"#;

#[test]
fn absent_catalog_yields_unknown_with_no_model() -> Result<()> {
    with_db(async |pool| {
        let facts = read_spawn_catalog_facts(&pool, "fixture-provider", "missing", &[]).await?;
        assert!(matches!(facts.target, TargetCatalogMatch::Unknown));
        assert!(facts.matched_model.is_none());
        assert!(facts.serving_providers.is_empty());
        Ok(())
    })
}

#[test]
fn alias_match_preserves_catalog_reasoning_facts() -> Result<()> {
    with_db(async |pool| {
        batch(&pool, CATALOG_FIXTURE).await?;
        let facts = read_spawn_catalog_facts(&pool, "codex", "fixture-alias", &["droid"]).await?;
        ensure!(
            matches!(facts.target, TargetCatalogMatch::Served),
            "an alias in a non-authoritative snapshot still matches"
        );
        let model = facts.matched_model.expect("matched catalog row");
        assert_eq!(model.kind, CatalogMatchKind::Alias);
        assert_eq!(model.canonical_model, "fixture-model");
        assert!(!model.available);
        assert!(matches!(model.reasoning, ReasoningSupport::Known));
        assert_eq!(
            model.supported_efforts.as_deref(),
            Some(["low".to_owned(), "high".to_owned()].as_slice())
        );
        assert_eq!(model.default_effort.as_deref(), Some("high"));
        assert!(facts.serving_providers.is_empty());
        Ok(())
    })
}

#[test]
fn miss_preserves_authority_and_reports_only_requested_peers() -> Result<()> {
    with_db(async |pool| {
        batch(&pool, CATALOG_FIXTURE).await?;
        let facts =
            read_spawn_catalog_facts(&pool, "claude", "fixture-alias", &["claude", "droid"])
                .await?;
        assert!(matches!(
            facts.target,
            TargetCatalogMatch::AuthoritativeMiss
        ));
        assert!(facts.matched_model.is_none());
        assert_eq!(facts.serving_providers, ["droid"]);

        let facts =
            read_spawn_catalog_facts(&pool, "codex", "missing", &["claude", "droid"]).await?;
        assert!(matches!(facts.target, TargetCatalogMatch::Unknown));
        assert!(facts.serving_providers.is_empty());
        Ok(())
    })
}

#[test]
fn empty_effort_list_is_distinct_from_absent_effort_facts() -> Result<()> {
    with_db(async |pool| {
        batch(&pool, CATALOG_FIXTURE).await?;
        let facts = read_spawn_catalog_facts(&pool, "droid", "empty-efforts", &[]).await?;
        let model = facts.matched_model.expect("matched catalog row");
        assert_eq!(model.kind, CatalogMatchKind::Canonical);
        assert!(matches!(model.reasoning, ReasoningSupport::Unsupported));
        assert_eq!(model.supported_efforts.as_deref(), Some([].as_slice()));
        assert!(model.default_effort.is_none());

        let facts = read_spawn_catalog_facts(&pool, "droid", "peer-model", &[]).await?;
        let model = facts.matched_model.expect("matched catalog row");
        assert!(matches!(model.reasoning, ReasoningSupport::Unknown));
        assert!(model.supported_efforts.is_none());
        Ok(())
    })
}
