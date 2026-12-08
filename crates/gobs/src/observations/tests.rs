use serde_json::json;

use super::decode_sample_keys;

// Expected lists are Python _row_from_db's answers for the same stored values.
#[test]
fn stored_keys_decode_as_python_reads_them() {
    assert_eq!(
        decode_sample_keys(json!(["a", 1, true, null])),
        ["a", "1", "True", "None"]
    );
    assert_eq!(decode_sample_keys(json!(r#"["a",false]"#)), ["a", "False"]);
    assert_eq!(decode_sample_keys(json!(r#"{"k":1}"#)), ["k"]);
    assert_eq!(decode_sample_keys(json!(r#""ab""#)), ["a", "b"]);
    assert!(decode_sample_keys(json!("not json")).is_empty());
    assert!(decode_sample_keys(json!({"k": 1})).is_empty());
}
