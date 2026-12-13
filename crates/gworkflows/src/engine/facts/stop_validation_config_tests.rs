use gobby_runtime::classifier::{ValidationDetectionConfig, classify_validation_command};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{StopValidationConfigError, resolve_stop_validation_config};

#[derive(Deserialize)]
struct ConfigCase {
    name: String,
    base: ValidationDetectionConfig,
    metadata: Option<Map<String, Value>>,
    #[serde(flatten)]
    expected: Expected,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Expected {
    Resolved {
        answer: ValidationDetectionConfig,
        probes: Vec<Probe>,
    },
    Invalid {
        error_field: String,
    },
}

#[derive(Deserialize)]
struct Probe {
    command: String,
    #[serde(rename = "match")]
    expected: Option<CommandMatch>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct CommandMatch {
    id: String,
    categories: Vec<String>,
}

#[test]
fn stop_validation_config_matches_python_and_refuses_invalid_fields() {
    let fixture =
        include_str!("../../../tests/fixtures/rule_1h_facts/stop_validation_config.jsonl");
    let mut row_count = 0;
    for row in fixture.lines() {
        row_count += 1;
        let case: ConfigCase = serde_json::from_str(row).expect("valid stop validation config row");
        let resolved = resolve_stop_validation_config(&case.base, case.metadata.as_ref());
        match case.expected {
            Expected::Resolved { answer, probes } => {
                let resolved = resolved.unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
                assert_eq!(resolved, answer, "{}", case.name);
                for probe in probes {
                    let matched = classify_validation_command(&probe.command, Some(&resolved)).map(
                        |matched| CommandMatch {
                            id: matched.matcher_id,
                            categories: matched.categories,
                        },
                    );
                    assert_eq!(matched, probe.expected, "{}: {}", case.name, probe.command);
                }
            }
            Expected::Invalid { error_field } => {
                let Err(StopValidationConfigError { field }) = resolved else {
                    panic!("{}: expected an invalid configuration field", case.name);
                };
                assert_eq!(field, error_field, "{}", case.name);
            }
        }
    }
    assert_eq!(row_count, 23);
}
