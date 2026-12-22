use std::collections::BTreeMap;

use gobby_core::config::plan_file_limit::{KEY, MAXIMUM, MINIMUM};

use super::super::schema::{Bounds, Node, Schema, member};
use super::super::{CARRIER, Carrier, Spec};
use super::{CandidateError, ConfigPatch, StoredConfig, assemble, validate_candidate_in};
use crate::json::Json;

#[test]
fn native_plan_limit_validates_with_python_owned_value() {
    let mut registry = Carrier::load(CARRIER).expect("recorded config carrier");
    assert!(
        registry
            .exact
            .insert(KEY.to_owned(), registry.specs.len())
            .is_none()
    );
    registry.specs.push(Spec {
        key: KEY.to_owned(),
        pattern: false,
        visibility: "public".to_owned(),
        activation: "live".to_owned(),
        secrecy: "none".to_owned(),
        source_path: None,
        placeholders: Vec::new(),
        reference_fields: Vec::new(),
        schema: Schema {
            root: Node::Int(Bounds {
                ge: Some(integer(MINIMUM)),
                le: Some(integer(MAXIMUM)),
                ..Bounds::default()
            }),
            refs: Default::default(),
            functions: Default::default(),
        },
        fields: Vec::new(),
    });

    let stored = StoredConfig {
        overrides: Vec::new(),
        bindings: BTreeMap::new(),
    };
    for bytes in [MINIMUM, MAXIMUM] {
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
        assert!(
            member(&document, "gobby_tasks")
                .and_then(|settings| member(settings, "plan_file_max_bytes"))
                .is_none()
        );
    }
    for invalid in [
        integer(0),
        integer(MAXIMUM + 1),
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
