use std::collections::BTreeMap;

use gobby_core::config::plan_file_limit::KEY;

use super::super::schema::member;
use super::super::{CARRIER, Carrier};
use super::{CandidateError, ConfigPatch, StoredConfig, assemble, validate_candidate_in};
use crate::json::Json;

#[test]
fn registered_plan_limit_validates_with_python_owned_value() {
    let registry = Carrier::load(CARRIER).expect("recorded config carrier");
    let stored = StoredConfig {
        overrides: Vec::new(),
        bindings: BTreeMap::new(),
    };
    for bytes in [1, 64 * 1024 * 1024 + 1, u64::MAX] {
        let patch = mixed_patch(integer(bytes));
        let accepted = validate_candidate_in(&registry, &patch, &stored, BTreeMap::new(), false)
            .expect("mixed native and Python candidate");
        assert_eq!(accepted.values, patch.values);
        let document = assemble(&registry, &accepted.values, &stored.bindings)
            .unwrap_or_else(|_| panic!("accepted values must assemble"));
        assert_eq!(
            member(&document, "gobby_tasks")
                .and_then(|settings| member(settings, "show_result_on_create")),
            Some(&Json::Bool(true))
        );
        assert!(member(&document, KEY).is_none());
        assert_eq!(
            member(&document, "gobby_tasks")
                .and_then(|settings| member(settings, "plan_file_max_bytes")),
            Some(&integer(bytes))
        );
    }
    for invalid in [
        integer(0),
        Json::Int("-1".to_owned()),
        Json::Str("4096".to_owned()),
    ] {
        assert!(matches!(
            validate_candidate_in(&registry, &mixed_patch(invalid), &stored, BTreeMap::new(), false),
            Err(CandidateError::Invalid { key: Some(key), .. }) if key == KEY
        ));
    }
}

fn mixed_patch(value: Json) -> ConfigPatch {
    ConfigPatch {
        values: vec![
            (
                "gobby-tasks.show_result_on_create".to_owned(),
                Json::Bool(true),
            ),
            (KEY.to_owned(), value),
        ],
        unset: Default::default(),
        secrets: Vec::new(),
    }
}

fn integer(value: u64) -> Json {
    Json::Int(value.to_string())
}
