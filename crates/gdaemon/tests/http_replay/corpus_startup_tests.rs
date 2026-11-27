//! Replays `tests/contracts/startup_config_vectors.json` through [`load_manifest`], the vectors
//! the Python loader replays in `tests/contracts/test_corpus_startup_config.py`.

use serde_json::{Value, json};

use super::super::{CorpusError, load_manifest};
use crate::http_replay::{contracts_dir, read_value};

type Outcomes = Vec<(String, Option<String>)>;

/// The refusal detail `load_manifest` gives for a manifest whose only startup entry holds
/// `config`, or `None` when the manifest loads.
fn refusal_detail(family: &str, config: &Value) -> Option<String> {
    let dir = tempfile::tempdir().expect("manifest dir");
    let path = dir.path().join("manifest.json");
    let manifest = json!({
        "schema_version": 3,
        "cases": [],
        "families": {family: {"parity": "proxy", "origin": "python"}},
        "startup": {family: {"config": config}},
    });
    std::fs::write(&path, manifest.to_string()).expect("write manifest");
    match load_manifest(&path) {
        Ok(_) => None,
        Err(CorpusError::Shape { case, detail }) if case == path.display().to_string() => {
            Some(detail)
        }
        Err(other) => Some(other.to_string()),
    }
}

/// The observed and the expected outcome of each vector that is (or is not) refused.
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
        observed.push((name.clone(), refusal_detail(family, &vector["config"])));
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
