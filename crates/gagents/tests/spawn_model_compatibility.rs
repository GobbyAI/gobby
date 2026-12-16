use gobby_agents::spawn_model_compatibility::{
    ModelCapabilityFacts, SpawnModelIncompatibility, TargetCatalogMatch,
    check_spawn_model_compatibility,
};

const MISS: ModelCapabilityFacts<'_> = ModelCapabilityFacts {
    target: TargetCatalogMatch::AuthoritativeMiss,
    serving_providers: &[],
};
const UNKNOWN: ModelCapabilityFacts<'_> = ModelCapabilityFacts {
    target: TargetCatalogMatch::Unknown,
    serving_providers: &[],
};
const SERVED: ModelCapabilityFacts<'_> = ModelCapabilityFacts {
    target: TargetCatalogMatch::Served,
    serving_providers: &["claude"],
};

#[test]
fn absent_and_generation_endpoint_selectors_bypass_the_catalog() {
    for model in [
        None,
        Some(" "),
        Some(" Inherit "),
        Some("<unknown>"),
        Some("local"),
        Some("endpoint"),
        Some(" endpoint:synthetic "),
    ] {
        assert_eq!(
            check_spawn_model_compatibility("codex", model, MISS, None),
            Ok(())
        );
    }
}

#[test]
fn endpoint_like_model_names_still_use_the_catalog() {
    for model in ["endpoint-v2", "Endpoint:synthetic", "local-model"] {
        assert_eq!(
            check_spawn_model_compatibility("codex", Some(model), MISS, None),
            Err(SpawnModelIncompatibility {
                provider: "codex",
                model,
                compatible_providers: vec![]
            })
        );
    }
}

#[test]
fn catalog_hit_never_uses_later_facts() {
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), SERVED, Some(MISS)),
        Ok(())
    );
}

#[test]
fn cold_start_unknown_passes_without_refresh() {
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), UNKNOWN, None),
        Ok(())
    );
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), UNKNOWN, Some(MISS)),
        Ok(())
    );
}

#[test]
fn incompatible_model_reports_sorted_other_providers_even_at_cold_start() {
    let facts = ModelCapabilityFacts {
        serving_providers: &["grok", "codex", "claude", "grok"],
        ..UNKNOWN
    };
    assert_eq!(
        check_spawn_model_compatibility("codex", Some(" opaque "), facts, None),
        Err(SpawnModelIncompatibility {
            provider: "codex",
            model: "opaque",
            compatible_providers: vec!["claude", "grok"]
        })
    );
}

#[test]
fn missing_refresh_facts_preserve_an_authoritative_miss() {
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), MISS, None),
        Err(SpawnModelIncompatibility {
            provider: "codex",
            model: "opaque",
            compatible_providers: vec![]
        })
    );
}

#[test]
fn new_authoritative_miss_replaces_the_old_alternative_list() {
    let stale = ModelCapabilityFacts {
        serving_providers: &["droid"],
        ..MISS
    };
    let refreshed = ModelCapabilityFacts {
        serving_providers: &["grok", "claude"],
        ..MISS
    };
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), stale, Some(refreshed)),
        Err(SpawnModelIncompatibility {
            provider: "codex",
            model: "opaque",
            compatible_providers: vec!["claude", "grok"]
        })
    );
}

#[test]
fn failure_to_refresh_keeps_the_original_alternatives_but_a_fresh_hit_clears_them() {
    let stale = ModelCapabilityFacts {
        serving_providers: &["grok"],
        ..UNKNOWN
    };
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), stale, None),
        Err(SpawnModelIncompatibility {
            provider: "codex",
            model: "opaque",
            compatible_providers: vec!["grok"]
        })
    );
    assert_eq!(
        check_spawn_model_compatibility("codex", Some("opaque"), stale, Some(SERVED)),
        Ok(())
    );
}
