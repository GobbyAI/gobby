use std::collections::BTreeSet;

use gobby_workflows::condition::helpers::definition_pins::{
    PinRefusal, definition_pins, load_yaml,
};

// Python oracle: yaml_oracle.json (sha256
// 5b84ccd58732b74f1bcf94fb4f70e870764f0e50a6220848a96763004996d235).
// Oracle script sha256 f388af515cb1ccf15ca2ab91f78c8164d12f08f13630c1dd1fccbc1eab97c26b.
// The condition-level depth/resource dispositions are injected in v2;
// this file never materializes the oracle's deep resource input.

#[test]
fn yaml_loader_treats_ordinary_syntax_errors_as_no_document() {
    for (case, source) in [
        ("scanner", "key: @bad\n"),
        ("parser", "- a\nb: c\n"),
        ("unknown_anchor", "a: *missing\n"),
        ("second_document", "a: 1\n---\nb: 2\n"),
    ] {
        assert!(matches!(load_yaml(source), Ok(None)), "{case}");
    }
}

#[test]
fn yaml_pin_analysis_refuses_ambiguous_mapping_semantics() {
    let names = BTreeSet::from(["quartz".to_owned(), "on".to_owned()]);
    for (case, source) in [
        (
            "duplicate_key",
            "---\nworkflow: synthetic-other\nworkflow: quartz\n",
        ),
        (
            "merge_key",
            "---\nbase: &base {type: agent}\nchild:\n  <<: *base\n  name: quartz\n",
        ),
        ("ambiguous_scalar", "---\nagent: on\n"),
    ] {
        assert_eq!(
            definition_pins(source, &names),
            Err(PinRefusal::Resource),
            "{case}"
        );
    }
}
