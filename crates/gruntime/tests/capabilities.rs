//! The native capability port matches Python's capabilities_from_snapshot for every
//! committed vector.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use gobby_core::grant::{
    FalkorCapability, GrantCapabilities, PostgresCapability, QdrantCapability,
};
use gobby_runtime::capabilities::{
    ProjectionGrantPolicy, capabilities_from_snapshot,
    capabilities_from_snapshot_with_projection_policy,
};
use serde_json::{Map, Value, json};

const VECTORS: &str = include_str!("fixtures/capability_vectors.json");

#[test]
fn capabilities_match_python_vectors() -> Result<()> {
    let document: Value = serde_json::from_str(VECTORS)?;
    let cases = document["cases"].as_array().cloned().unwrap_or_default();
    ensure!(
        !cases.is_empty(),
        "capability vectors must be generated from Python"
    );
    let postgres: PostgresCapability = serde_json::from_value(document["postgres"].clone())?;
    for case in &cases {
        let name = case["name"].as_str().unwrap_or_default();
        let values: Map<String, Value> = serde_json::from_value(case["values"].clone())?;
        let secrets: BTreeMap<String, Option<String>> =
            serde_json::from_value(case["secrets"].clone())?;
        let expected: GrantCapabilities = serde_json::from_value(case["expected"].clone())?;
        let actual = capabilities_from_snapshot(&values, &secrets, postgres.clone());
        assert_eq!(actual, expected, "capability vector {name}");
        let brokered = capabilities_from_snapshot_with_projection_policy(
            &values,
            &secrets,
            postgres.clone(),
            ProjectionGrantPolicy::Brokered,
        );
        assert_eq!(
            brokered, expected,
            "explicit brokered capability vector {name}"
        );

        let mut native_expected = expected;
        let keep = |operation: &gobby_core::grant::BrokerOperation| {
            !matches!(
                operation.name.as_str(),
                "clear_projection" | "rebuild_projection" | "invalidate_projection"
            )
        };
        if let FalkorCapability::Brokered { operations } = &mut native_expected.falkordb {
            operations.retain(keep);
        }
        if let QdrantCapability::Brokered { operations } = &mut native_expected.qdrant {
            operations.retain(keep);
        }
        native_expected.broker_operations.retain(keep);
        let native = capabilities_from_snapshot_with_projection_policy(
            &values,
            &secrets,
            postgres.clone(),
            ProjectionGrantPolicy::Native,
        );
        assert_eq!(native, native_expected, "native capability vector {name}");
    }
    Ok(())
}

#[test]
fn image_capable_endpoint_grants_no_image_extraction_capability() -> Result<()> {
    let document: Value = serde_json::from_str(VECTORS)?;
    let postgres: PostgresCapability = serde_json::from_value(document["postgres"].clone())?;
    let values: Map<String, Value> = serde_json::from_value(json!({
        "ai.generation.endpoints.multimodal.input_modalities": ["text", "image"],
        "voice.enabled": true,
        "voice.stt_enabled": true,
    }))?;
    let capabilities = capabilities_from_snapshot(&values, &BTreeMap::new(), postgres);
    let wire = serde_json::to_value(&capabilities)?;
    let keys: Vec<&str> = wire
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    ensure!(
        wire.get("audio_transcribe") == Some(&json!({"mode": "daemon"})),
        "the image endpoint snapshot still grants audio: {wire}"
    );
    ensure!(
        !keys.contains(&"vision_extract"),
        "an image-capable endpoint must grant no vision_extract capability: {keys:?}"
    );
    Ok(())
}
