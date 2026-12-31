use gobby_core::config::NODE_RELEASE_MANIFEST_MAX_BYTES_KEY;
use serde_json::{Map, json};

use super::{
    NodeSetupConfigError, SERVICE_COMMAND_TIMEOUT_KEY, positive_limit, service_command_timeout,
};

#[test]
fn before_enrollment_reads_the_native_default() {
    assert_eq!(
        positive_limit(None, NODE_RELEASE_MANIFEST_MAX_BYTES_KEY)
            .unwrap()
            .get(),
        1_048_576
    );
    assert_eq!(service_command_timeout(None).unwrap().as_secs(), 15);
}

#[test]
fn active_values_override_defaults_for_the_same_key() {
    let values = Map::from_iter([(SERVICE_COMMAND_TIMEOUT_KEY.to_owned(), json!(4))]);
    assert_eq!(service_command_timeout(Some(&values)).unwrap().as_secs(), 4);
    assert_eq!(
        positive_limit(Some(&values), NODE_RELEASE_MANIFEST_MAX_BYTES_KEY)
            .unwrap()
            .get(),
        1_048_576
    );
}

#[test]
fn rejects_malformed_config_and_reports_an_unregistered_default() {
    for invalid in [json!(0), json!(-1), json!(1.5), json!("4"), json!(null)] {
        let values = Map::from_iter([(SERVICE_COMMAND_TIMEOUT_KEY.to_owned(), invalid)]);
        assert!(matches!(
            service_command_timeout(Some(&values)),
            Err(NodeSetupConfigError::InvalidValue { .. })
        ));
    }
    assert!(matches!(
        positive_limit(None, "test.unregistered_node_limit"),
        Err(NodeSetupConfigError::MissingDefault { .. })
    ));
}
