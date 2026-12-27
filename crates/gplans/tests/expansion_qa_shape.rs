use gobby_plans::expansion::{check_shape, compile_qa_checkpoint};
use serde_json::json;

#[test]
fn compile_qa_keeps_the_recorded_single_check_checkpoint() {
    let valid_shape = json!({"tasks": [{}], "phases": [{}]});
    let shape = json!({
        "valid": true, "passed": true, "errors": [], "warnings": [], "details": {}
    });
    assert_eq!(check_shape(&valid_shape), shape);
    assert_eq!(
        compile_qa_checkpoint(&valid_shape),
        json!({
            "valid": true,
            "passed": true,
            "errors": [],
            "warnings": [],
            "details": {"check_0": shape}
        })
    );
}

#[test]
fn compile_qa_reports_malformed_collections_in_order() {
    let spec = json!({"tasks": ["leaf"], "phases": [], "dependencies": null});
    assert_eq!(
        check_shape(&spec),
        json!({
            "valid": false,
            "passed": false,
            "errors": [
                "Compiled spec tasks must be objects",
                "Compiled spec must include a non-empty phases list",
                "Compiled spec dependencies must be a list when present"
            ],
            "warnings": [],
            "details": {}
        })
    );
}
