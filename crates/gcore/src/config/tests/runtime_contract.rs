use crate::config::is_machine_config_key;

#[test]
fn rejects_unregistered_machine_key() {
    assert!(is_machine_config_key("ai.embeddings.model"));
    assert!(!is_machine_config_key("unknown.machine.key"));
}

#[test]
fn plan_file_limit_is_a_registered_key() {
    use crate::config::{
        Activation, activation_of, exact_key_default, is_registered_runtime_key, plan_file_limit,
        public_config_schema,
    };

    let key = plan_file_limit::KEY;
    assert!(is_registered_runtime_key(key));
    assert_eq!(activation_of(key), Some(Activation::Live));
    assert_eq!(exact_key_default(key), Some(&serde_json::json!(8_388_608)));
    assert_eq!(public_config_schema()["properties"][key]["type"], "integer");
}

#[test]
fn plan_file_limit_effective_reads_default_and_saturates() {
    use crate::config::{exact_key_default, plan_file_limit};

    let default = exact_key_default(plan_file_limit::KEY)
        .and_then(serde_json::Value::as_u64)
        .expect("registered plan limit has an integer default");
    assert_eq!(plan_file_limit::effective(None), default);
    assert_eq!(
        plan_file_limit::effective(Some(&serde_json::json!(1.5))),
        default
    );
    for bytes in [1, 64 * 1024 * 1024 + 1, u64::MAX] {
        assert_eq!(
            plan_file_limit::effective(Some(&serde_json::json!(bytes))),
            bytes
        );
    }
    let overflow = serde_json::from_str("18446744073709551616").expect("valid JSON number");
    assert_eq!(plan_file_limit::effective(Some(&overflow)), u64::MAX);
}

#[test]
fn retired_init_activity_grace_key_is_unregistered() {
    use crate::config::is_registered_runtime_key;

    // A stale compiled contract kept accepting this retired key, which can break
    // hub capture when config_store holds an env reference or secret marker for it.
    assert!(!is_registered_runtime_key(
        "terminals.init_activity_grace_seconds"
    ));
    assert!(is_registered_runtime_key("terminals.init_timeout_seconds"));
}

#[test]
fn pool_recycle_timeout_is_a_restart_contract_key() {
    use crate::config::{Activation, activation_of, exact_key_default};

    let key = "database_concurrency.pool_recycle_timeout_ms";
    assert_eq!(exact_key_default(key), Some(&serde_json::json!(1000)));
    assert_eq!(activation_of(key), Some(Activation::RestartRequired));
}

#[test]
fn secret_bearing_keys_are_not_machine_exportable() {
    assert!(!is_machine_config_key("ai.embeddings.api_key"));
    assert!(!is_machine_config_key("databases.falkordb.password"));
    assert!(!is_machine_config_key("databases.qdrant.api_key"));
}

#[test]
fn secret_reference_keys_follow_the_contract() {
    use crate::config::is_secret_reference_key;

    // Exact keys with reference secrecy.
    assert!(is_secret_reference_key("ai.embeddings.api_key"));
    assert!(is_secret_reference_key("databases.falkordb.password"));
    assert!(is_secret_reference_key("databases.qdrant.api_key"));

    // Pattern keys: only the {field} segments with reference secrecy qualify.
    assert!(is_secret_reference_key(
        "ai.generation.endpoints.mine.api_key"
    ));
    assert!(!is_secret_reference_key(
        "ai.generation.endpoints.mine.api_base"
    ));

    // Non-secret and unregistered keys never qualify.
    assert!(!is_secret_reference_key("ai.embeddings.model"));
    assert!(!is_secret_reference_key("databases.falkordb.host"));
    assert!(!is_secret_reference_key("unknown.machine.key"));
}

mod typed_contract {
    //! The typed contract against the checked-in asset and the policy vectors
    //! that `scripts/generate_runtime_config_contract.py` records from Python's
    //! own `_dump`, `_public_projection`, `resolve` and removed-key check.

    use serde_json::{Map, Value};

    use crate::config::{
        Activation, ValuePolicy, activation_of, export_policy, is_removed_key,
        public_config_schema, public_policy, structured_identity_field,
    };

    const CONTRACT: &str = include_str!("../../../assets/config/runtime_config_contract.json");
    const VECTORS: &str = include_str!("fixtures/contract_policy_vectors.json");
    const PRIVATE_ENTRY_FIELDS: [&str; 3] = ["key", "daemonKey", "identityField"];

    fn parsed(text: &str) -> Value {
        serde_json::from_str(text).expect("checked-in JSON parses")
    }

    fn entries(contract: &Value) -> Vec<&Map<String, Value>> {
        ["exactKeys", "patterns"]
            .iter()
            .flat_map(|section| contract[*section].as_array().expect("entry array"))
            .map(|entry| entry.as_object().expect("entry object"))
            .collect()
    }

    fn entry_name(entry: &Map<String, Value>) -> &str {
        entry
            .get("key")
            .or_else(|| entry.get("pattern"))
            .and_then(Value::as_str)
            .expect("entry has a key or a pattern")
    }

    fn vectors() -> Vec<Value> {
        parsed(VECTORS)["vectors"]
            .as_array()
            .expect("vector array")
            .clone()
    }

    fn expected_policy(value: &Value) -> Option<ValuePolicy> {
        match value {
            Value::String(kind) if kind == "skip" => None,
            Value::String(kind) if kind == "plain" => Some(ValuePolicy::Plain),
            Value::String(kind) if kind == "reference" => Some(ValuePolicy::Reference),
            Value::Array(fields) => Some(ValuePolicy::MaskItems(
                fields
                    .iter()
                    .map(|field| field.as_str().expect("field name").to_owned())
                    .collect(),
            )),
            other => panic!("unknown policy vector {other}"),
        }
    }

    fn expected_activation(value: &Value) -> Option<Activation> {
        match value.as_str() {
            None => None,
            Some("live") => Some(Activation::Live),
            Some("restart_required") => Some(Activation::RestartRequired),
            Some("managed") => Some(Activation::Managed),
            Some(other) => panic!("unknown activation vector {other}"),
        }
    }

    #[test]
    fn specs_parse_every_contract_field() {
        let contract = parsed(CONTRACT);
        let native = parsed(include_str!(
            "../../../assets/config/native_runtime_contract.json"
        ));
        let schema = public_config_schema();
        let properties = schema["properties"].as_object().expect("schema properties");
        let mut public = 0;
        for entry in entries(&contract).into_iter().chain(entries(&native)) {
            let name = entry_name(entry);
            assert!(
                entry.get("daemonKey").and_then(Value::as_bool).is_some(),
                "{name} carries daemonKey"
            );
            if entry["visibility"] != "public" {
                assert!(!properties.contains_key(name), "{name} is not public");
                continue;
            }
            public += 1;
            let mut expected = entry.clone();
            for field in PRIVATE_ENTRY_FIELDS {
                expected.remove(field);
            }
            assert_eq!(
                properties.get(name),
                Some(&Value::Object(expected)),
                "{name} round-trips every public field"
            );
        }
        assert_eq!(properties.len(), public);
    }

    #[test]
    fn removed_keys_match_registry() {
        let contract = parsed(CONTRACT);
        assert!(contract["removedKeys"]["keys"].is_array());
        assert!(contract["removedKeys"]["sections"].is_array());
        let mut removed = 0;
        for vector in vectors() {
            let key = vector["key"].as_str().expect("vector key");
            let expected = vector["removed"].as_bool().expect("removed flag");
            removed += usize::from(expected);
            assert_eq!(is_removed_key(key), expected, "is_removed_key({key})");
        }
        assert!(removed > 0, "the vectors exercise removed keys");
    }

    #[test]
    fn export_and_public_policy_resolve_like_registry() {
        let vectors = vectors();
        for vector in &vectors {
            let key = vector["key"].as_str().expect("vector key");
            assert_eq!(
                export_policy(key),
                expected_policy(&vector["export"]),
                "export_policy({key})"
            );
            assert_eq!(
                public_policy(key),
                expected_policy(&vector["public"]),
                "public_policy({key})"
            );
            assert_eq!(
                activation_of(key),
                expected_activation(&vector["activation"]),
                "activation_of({key})"
            );
            assert_eq!(
                structured_identity_field(key),
                vector["identityField"].as_str(),
                "structured_identity_field({key})"
            );
        }
        for kind in ["skip", "plain", "reference"] {
            assert!(
                vectors
                    .iter()
                    .any(|vector| vector["export"] == kind && vector["public"] == kind),
                "the vectors cover {kind} on both surfaces"
            );
        }
        assert!(
            vectors.iter().any(|vector| vector["export"].is_array()),
            "the vectors cover masked structured items"
        );
    }

    #[test]
    fn public_schema_carries_no_private_metadata() {
        let schema = public_config_schema();
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema.as_object().map(Map::len), Some(4));
        let rendered = schema.to_string();
        for private in ["daemonKey", "identityField", "removedKeys"] {
            assert!(
                !rendered.contains(private),
                "{private} stays out of the public schema"
            );
        }
        for property in schema["properties"]
            .as_object()
            .expect("properties")
            .values()
        {
            assert_eq!(property["visibility"], "public");
        }
    }
}
