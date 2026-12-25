use std::fs;
use std::path::Path;

#[test]
fn registry_source_is_canonical() -> anyhow::Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/config/runtime_config_registry.json");
    let raw = fs::read_to_string(&source).unwrap_or_else(|error| {
        panic!("canonical runtime config registry {}: {error}", source.display())
    });
    let registry: serde_json::Value = serde_json::from_str(&raw)?;
    assert!(registry["entries"].is_array(), "registry must declare entries");
    Ok(())
}
