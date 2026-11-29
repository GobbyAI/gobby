//! Replays `tests/contracts/startup_config_vectors.json` through [`load_manifest`], the vectors
//! the Python loader replays in `tests/contracts/test_corpus_startup_config.py`.

use serde_json::{Value, json};

use super::super::{CorpusError, load_manifest};
use crate::http_replay::{contracts_dir, read_value};

type Outcomes = Vec<(String, Option<String>)>;

/// The refusal detail `load_manifest` gives for a one-family manifest with `fields` laid over
/// it, or `None` when the manifest loads.
fn load_detail(family: &str, fields: &Value) -> Option<String> {
    let dir = tempfile::tempdir().expect("manifest dir");
    let path = dir.path().join("manifest.json");
    let mut manifest = json!({
        "schema_version": 3,
        "cases": [],
        "families": {family: {"parity": "proxy", "origin": "python"}},
    });
    for (key, value) in fields.as_object().expect("vector manifest fields") {
        manifest[key] = value.clone();
    }
    std::fs::write(&path, manifest.to_string()).expect("write manifest");
    match load_manifest(&path) {
        Ok(_) => None,
        Err(CorpusError::Shape { case, detail }) if case == path.display().to_string() => {
            Some(detail)
        }
        Err(other) => Some(other.to_string()),
    }
}

/// The observed and the expected outcome of each config vector that is (or is not) refused.
fn outcomes(refused: bool) -> (Outcomes, Outcomes) {
    let file = read_value(&contracts_dir().join("startup_config_vectors.json"));
    let family = file["family"].as_str().expect("vector family");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for vector in file["vectors"].as_array().expect("vector list") {
        let error = vector["error"].as_str().map(str::to_owned);
        if error.is_some() != refused {
            continue;
        }
        let name = vector["name"].as_str().expect("vector name").to_owned();
        let fields = json!({"startup": {family: {"config": vector["config"]}}});
        observed.push((name.clone(), load_detail(family, &fields)));
        expected.push((name, error));
    }
    (observed, expected)
}

#[test]
fn load_manifest_admits_each_admitted_startup_config_vector() {
    let (observed, expected) = outcomes(false);
    assert!(!expected.is_empty(), "the vectors admit no startup config");
    assert_eq!(
        observed, expected,
        "load_manifest refused a startup config the vectors admit"
    );
}

#[test]
fn load_manifest_refuses_each_malformed_startup_config_with_the_shared_detail() {
    let (observed, expected) = outcomes(true);
    assert!(!expected.is_empty(), "the vectors refuse no startup config");
    assert_eq!(
        observed, expected,
        "load_manifest's startup config refusals differ from the vectors"
    );
}

#[test]
fn load_manifest_gives_each_manifest_vector_its_shared_outcome() {
    let file = read_value(&contracts_dir().join("startup_config_vectors.json"));
    let family = file["family"].as_str().expect("vector family");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for vector in file["manifest_vectors"]
        .as_array()
        .expect("manifest vector list")
    {
        let name = vector["name"].as_str().expect("vector name").to_owned();
        observed.push((name.clone(), load_detail(family, &vector["manifest"])));
        expected.push((name, vector["error"].as_str().map(str::to_owned)));
    }
    assert!(
        expected.iter().any(|(_, error)| error.is_none()),
        "no manifest vector is admitted"
    );
    assert_eq!(
        observed, expected,
        "load_manifest's manifest outcomes differ from the vectors"
    );
}

#[test]
fn every_key_vector_matches_the_rust_loader_startup_keys() {
    let file = read_value(&contracts_dir().join("startup_config_vectors.json"));
    let family = file["family"].as_str().expect("vector family");
    let vector = file["manifest_vectors"]
        .as_array()
        .expect("manifest vectors")
        .iter()
        .find(|vector| vector["name"] == "every_startup_key")
        .expect("every-key vector");
    let entry = vector["manifest"]["startup"][family]
        .as_object()
        .expect("every-key startup entry");
    let vector_keys: std::collections::BTreeSet<_> = entry.keys().map(String::as_str).collect();
    assert_eq!(
        std::collections::BTreeSet::from(super::STARTUP_KEYS),
        vector_keys,
        "the shared every-key vector and the Rust loader's startup keys differ"
    );
}

#[test]
fn load_manifest_gives_each_fake_reply_pacing_vector_its_shared_outcome() {
    let file = read_value(&contracts_dir().join("fake_reply_pacing_vectors.json"));
    let family = file["family"].as_str().expect("vector family");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for vector in file["manifest_vectors"]
        .as_array()
        .expect("pacing vector list")
    {
        let name = vector["name"].as_str().expect("vector name").to_owned();
        observed.push((name.clone(), load_detail(family, &vector["manifest"])));
        expected.push((name, vector["error"].as_str().map(str::to_owned)));
    }
    assert!(
        expected.iter().any(|(_, error)| error.is_none()),
        "no pacing vector is admitted"
    );
    assert!(
        expected.iter().any(|(_, error)| error.is_some()),
        "no pacing vector is refused"
    );
    assert_eq!(
        observed, expected,
        "load_manifest's fake reply pacing outcomes differ from the vectors"
    );
}
