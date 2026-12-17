use serde_json::{Value, json};

/// Fill in flags omitted by a Python aggregate run without changing its stored options.
pub(super) fn normalized(options: &Value) -> Value {
    json!({
        "dry_run": truthy(&options["dry_run"]),
        "skip_consolidation": truthy(&options["skip_consolidation"]),
        "memory_type": options["memory_type"],
        "project_id": options["project_id"],
        "global_only": truthy(&options["global_only"]),
        "include_global": options["include_global"],
        "full_sweep": truthy(&options["full_sweep"]),
    })
}

/// Compare normalized options. An all-due run covers a compatible project request.
pub(super) fn covers(active: &Value, request: &Value) -> bool {
    active == request
        || (active["project_id"].is_null()
            && active["global_only"] == false
            && !request["project_id"].is_null()
            && request["global_only"] == false
            && request["include_global"] != false
            && ["dry_run", "skip_consolidation", "memory_type", "full_sweep"]
                .into_iter()
                .all(|flag| active[flag] == request[flag]))
}

pub(super) fn scope(options: &Value) -> String {
    if options["global_only"] == true {
        "global".into()
    } else if options["project_id"].is_null() {
        "all".into()
    } else {
        let project = &options["project_id"];
        let project = project
            .as_str()
            .map_or_else(|| project.to_string(), str::to_owned);
        format!("project:{project}")
    }
}

pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}
