use std::sync::LazyLock;

use serde_json::Value;

static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../contracts/embedding_catalog.v1.json"))
        .expect("the checked-in embedding catalog is valid JSON")
});

static PICKER: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    CATALOG["picker"]
        .as_array()
        .expect("the recorded catalog contains a picker")
        .iter()
        .map(|key| key.as_str().expect("picker keys are strings"))
        .collect()
});

pub fn catalog_summary() -> Vec<Value> {
    CATALOG["summary"]
        .as_array()
        .expect("the recorded catalog contains a summary")
        .clone()
}

pub fn picker_keys() -> &'static [&'static str] {
    PICKER.as_slice()
}

pub fn default_catalog_id() -> Option<&'static str> {
    CATALOG["default"].as_str()
}

pub fn catalog_model_for_provider(key: &str, provider: &str) -> Option<&'static str> {
    let models = CATALOG["provider_models"].get(key)?;
    // The oracle's OpenAI entry records the catalog-key fallback for all other providers.
    models.get(provider).unwrap_or(&models["openai"]).as_str()
}
