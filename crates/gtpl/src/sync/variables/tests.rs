use serde_json::json;

use super::*;

// The digest expectations come from Python's compute_definition_hash.
#[test]
fn embedded_variable_lookup_uses_last_sorted_yaml_and_hashes_only_projection() {
    const ASSETS: AssetTree = AssetTree::new(&[
        (
            "workflows/variables/a.yaml",
            b"variables: {fixture-order: {value: 1}}",
        ),
        (
            "workflows/variables/nested.yaml",
            b"variables: {fixture-path-order: {value: 1}}",
        ),
        (
            "workflows/variables/nested/b.yaml",
            "tags: [fixture-tag]\nvariables:\n  fixture-order:\n    value: {z: 2, a: [café, true]}\n    description: é\n    enabled: false\n  fixture-path-order: {value: 2}\n"
                .as_bytes(),
        ),
        (
            "workflows/variables/z.yml",
            b"variables: {fixture-order: {value: 3}}",
        ),
        (
            "workflows/variables_other/z.yaml",
            b"variables: {fixture-order: {value: 4}}",
        ),
    ]);

    let found = variable_template_from(&ASSETS, "fixture-order").expect("embedded variable");
    assert_eq!(found.default_value, json!({"z": 2, "a": ["café", true]}));
    assert_eq!(found.description.as_deref(), Some("é"));
    assert_eq!(
        found.definition_hash,
        "adfb80b090fb6b5eb8ec3f64885b7d64ff7784da9fe3ce334be5595dd51baad6"
    );
    assert!(variable_template_from(&ASSETS, "Fixture-order").is_none());
    assert!(variable_template_from(&ASSETS, "fixture-order-extra").is_none());

    // Python orders "nested/b.yaml" before its sibling "nested.yaml".
    let found = variable_template_from(&ASSETS, "fixture-path-order").expect("embedded variable");
    assert_eq!(found.default_value, json!(1));
}

#[test]
fn embedded_variable_lookup_projects_missing_value_and_empty_description() {
    const EMPTY: AssetTree = AssetTree::new(&[(
        "workflows/variables/fixture.yaml",
        b"variables: {fixture-null: {description: ''}}",
    )]);
    const NULL: AssetTree = AssetTree::new(&[(
        "workflows/variables/fixture.yaml",
        b"variables: {fixture-null: {description: null}}",
    )]);
    const MISSING: AssetTree = AssetTree::new(&[(
        "workflows/variables/fixture.yaml",
        b"variables: {fixture-null: {}}",
    )]);

    for assets in [&EMPTY, &NULL, &MISSING] {
        let found = variable_template_from(assets, "fixture-null").expect("embedded variable");
        assert_eq!(found.default_value, Value::Null);
        assert_eq!(found.description, None);
        assert_eq!(
            found.definition_hash,
            "f1534afaf7094c69a4c5db92daccaf2eeee7f7f364bdd4a070ca9715e01c1974"
        );
    }
}

#[test]
fn embedded_variable_lookup_keeps_previous_valid_entry() {
    const ASSETS: AssetTree = AssetTree::new(&[
        (
            "workflows/variables/a.yaml",
            b"variables: {fixture-stays: {value: 7, description: typed}}",
        ),
        ("workflows/variables/b.yaml", b"\xff"),
        ("workflows/variables/c.yaml", b"variables: ["),
        ("workflows/variables/d.yaml", b"[true]"),
        (
            "workflows/variables/e.yaml",
            b"variables: {fixture-stays: [false]}",
        ),
        (
            "workflows/variables/f.yaml",
            b"variables: {fixture-stays: {value: 8, description: true}, fixture-invalid: {description: false}}",
        ),
    ]);

    let found = variable_template_from(&ASSETS, "fixture-stays").expect("embedded variable");
    assert_eq!(found.default_value, json!(7));
    assert_eq!(found.description.as_deref(), Some("typed"));
    assert_eq!(
        found.definition_hash,
        "4f71731f81c3aa38fddb68ed380f152bb231d2b534e261f80c4f17316c0ced45"
    );
    assert!(variable_template_from(&ASSETS, "fixture-invalid").is_none());
}
