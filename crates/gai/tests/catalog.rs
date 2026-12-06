use std::path::Path;

use gobby_ai::switch::catalog::{
    catalog_model_for_provider, catalog_summary, default_catalog_id, picker_keys,
};
use serde_json::{Value, json};

#[test]
fn catalog_matches_python() {
    let summary = catalog_summary();
    assert!(
        !summary.is_empty(),
        "the native catalog must publish its entries"
    );
    let artifact =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("contracts/embedding_catalog.v1.json");
    let expected: Value =
        serde_json::from_slice(&std::fs::read(artifact).expect("recorded Python catalog"))
            .expect("valid catalog contract");
    assert_eq!(json!(summary), expected["summary"]);
    assert_eq!(json!(picker_keys()), expected["picker"]);
    assert_eq!(json!(default_catalog_id()), expected["default"]);
    for (key, models) in expected["provider_models"]
        .as_object()
        .expect("model mappings")
    {
        for (provider, model) in models.as_object().expect("provider mappings") {
            assert_eq!(
                json!(catalog_model_for_provider(key, provider)),
                *model,
                "{key} on {provider}",
            );
        }
    }
    assert_eq!(
        catalog_model_for_provider("unknown-catalog-key", "ollama"),
        None
    );
}
