//! Replays `tests/contracts/startup_config_vectors.json`, the vectors the Python loader
//! replays in `tests/contracts/test_corpus_startup_config.py`.

use super::check_startup_config;
use crate::http_replay::{contracts_dir, read_value};

type Outcomes = Vec<(String, Option<String>)>;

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
        let outcome = check_startup_config(family, &vector["config"]).err();
        observed.push((name.clone(), outcome));
        expected.push((name, error));
    }
    (observed, expected)
}

#[test]
fn the_rust_loader_admits_each_admitted_startup_config_vector() {
    let (observed, expected) = outcomes(false);
    assert!(!expected.is_empty(), "the vectors admit no startup config");
    assert_eq!(
        observed, expected,
        "the Rust loader refused a startup config the vectors admit"
    );
}

#[test]
fn the_rust_loader_refuses_each_malformed_startup_config_with_the_shared_detail() {
    let (observed, expected) = outcomes(true);
    assert!(!expected.is_empty(), "the vectors refuse no startup config");
    assert_eq!(
        observed, expected,
        "the Rust loader's startup config refusals differ from the vectors"
    );
}
