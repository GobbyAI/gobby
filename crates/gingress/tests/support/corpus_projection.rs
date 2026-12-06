use std::path::Path;

use serde_json::{Value, json};

pub struct Case {
    pub id: String,
    pub wire: Value,
    pub refused: Option<String>,
}

pub fn cases(layer: &str) -> Vec<Case> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts")
        .join(layer);
    let manifest = load(&root.join("manifest.json"));
    assert_eq!(manifest["schema_version"], 1, "{layer}");
    assert_eq!(manifest["layer"], layer, "{layer}");
    let kinds = manifest["case_kinds"].as_array().expect("case kinds");
    let sources = manifest["sources"].as_array().expect("envelope sources");
    let mut paths: Vec<_> = std::fs::read_dir(root.join("cases"))
        .expect("oracle cases directory")
        .map(|entry| entry.expect("oracle case path").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    let mut result = Vec::new();
    for path in paths {
        let document = load(&path);
        for row in document["cases"].as_array().expect("case list") {
            let id = row["id"].as_str().expect("case ID").to_owned();
            assert!(kinds.contains(&row["kind"]), "{id}: unknown case kind");
            if row["kind"] == "route_refusal" {
                result.push(Case {
                    id,
                    wire: row["request"].clone(),
                    refused: Some(row["refusal"].as_str().expect("refusal kind").into()),
                });
            } else {
                // Direct pipeline events already contain a normalized HookEvent.
                if layer == "pipeline" && row.get("source").is_none() && row["event"].is_object() {
                    continue;
                }
                assert!(sources.contains(&row["source"]), "{id}: unknown source");
                if let Some(hook_type) = row["hook_type"].as_str()
                    && row["payload"].is_object()
                {
                    result.push(Case {
                        id,
                        wire: json!({"schema_version": 1, "hook_type": hook_type,
                            "source": row["source"], "input_data": row["payload"]}),
                        refused: None,
                    });
                }
            }
        }
    }
    assert!(!result.is_empty(), "empty oracle projection: {layer}");
    result
}

fn load(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path:?}: {error}"))
}
