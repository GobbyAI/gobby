use std::{fs, path::Path};

use serde_json::{Value, json};

use super::RuleDefinitionBody;

#[test]
fn corpus_bodies_parse_and_rejects_are_counted() {
    let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/rules/cases");
    let mut accepted = 0;
    let mut rejected = 0;
    let mut expected_rejections = 0;

    for file in fs::read_dir(cases).expect("read the rule corpus") {
        let path = file.expect("read a corpus file entry").path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let source = fs::read(&path).expect("read rule cases");
        let document: Value = serde_json::from_slice(&source).expect("parse rule cases");
        for case in document["cases"].as_array().expect("rule case list") {
            let Some(rules) = case["rules"].as_array() else {
                continue;
            };
            for rule in rules {
                let mut body = rule.as_object().expect("corpus rule object").clone();
                // Strip row metadata before validating the body, as the recorder does.
                for field in [
                    "name",
                    "project_id",
                    "priority",
                    "enabled",
                    "sources",
                    "tags",
                ] {
                    body.remove(field);
                }
                let corrupt = body.remove("corrupt");
                let parsed = RuleDefinitionBody::parse(&Value::Object(body.clone()))
                    .unwrap_or_else(|error| panic!("{}: {error:?}", case["id"]));
                assert_eq!(parsed.normalized["event"], body["event"], "{}", case["id"]);
                accepted += 1;

                if let Some(corrupt) = corrupt {
                    expected_rejections += 1;
                    rejected += usize::from(RuleDefinitionBody::parse(&corrupt).is_err());
                }
            }
        }
    }

    assert!(accepted > 0, "the corpus must exercise accepted bodies");
    assert!(
        expected_rejections > 0,
        "the corpus must exercise malformed bodies"
    );
    assert_eq!(rejected, expected_rejections);
}

#[test]
fn rejects_invalid_effect_and_closure_shapes() {
    for event in ["task_close", "task_land"] {
        let body = json!({
            "event": event,
            "effects": [{"type": "block", "reason": "synthetic reason", "auto_approve": false}],
            "attestation_authorship": {
                "implementation_kind": "implementation",
                "maker_kinds": ["implementation", "validation"]
            }
        });
        let parsed = RuleDefinitionBody::parse(&body)
            .expect("an explicitly supplied effect default is permitted on a closure rule");
        assert_eq!(parsed.normalized["event"], event);

        let mut nondefault = body.clone();
        nondefault["effects"][0]["auto_approve"] = json!(true);
        assert!(RuleDefinitionBody::parse(&nondefault).is_err());

        let mut wrong_event = body;
        wrong_event["event"] = json!("before_tool");
        assert!(RuleDefinitionBody::parse(&wrong_event).is_err());
    }

    for invalid in [
        json!({"event": "before_tool", "effects": []}),
        json!({"event": "before_tool", "effects": [
            {"type": "block", "reason": "one"}, {"type": "block", "reason": "two"}
        ]}),
        json!({"event": "before_tool", "effects": [
            {"type": "block", "reason": "synthetic reason", "unrecognized": true}
        ]}),
        json!({"event": "task_close", "effects": [{"type": "block", "reason": "synthetic reason"}],
            "attestation_authorship": {"implementation_kind": "implementation", "maker_kinds": ["validation"]}
        }),
    ] {
        assert!(RuleDefinitionBody::parse(&invalid).is_err(), "{invalid}");
    }
}
