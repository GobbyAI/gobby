//! The fields Python's MCP models write for a result when the server left them out.

use serde_json::{Map, Value};

/// Adds each unset model field of `result` with Python's default. Set fields stay as they are.
pub(super) fn fill(result: &mut Value) {
    let Some(fields) = result.as_object_mut() else {
        return;
    };
    nulls(fields, &["_meta", "structuredContent"]);
    fields.entry("isError").or_insert(false.into());
    fields.entry("resultType").or_insert("complete".into());
    let blocks = fields.get_mut("content").and_then(Value::as_array_mut);
    for block in blocks
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        nulls(block, &["_meta", "annotations"]);
        model(
            block.get_mut("annotations"),
            &["audience", "priority", "lastModified"],
        );
        match block.get("type").and_then(Value::as_str) {
            Some("resource") => model(block.get_mut("resource"), &["_meta", "mimeType"]),
            Some("resource_link") => {
                nulls(
                    block,
                    &["title", "description", "mimeType", "size", "icons"],
                );
                let icons = block.get_mut("icons").and_then(Value::as_array_mut);
                for icon in icons.into_iter().flatten() {
                    model(Some(icon), &["mimeType", "sizes", "theme"]);
                }
            }
            _ => {}
        }
    }
}

/// The same for a resource read. Servers with the old handshake send no caching fields.
pub(super) fn fill_resource(result: &mut Value) {
    let Some(fields) = result.as_object_mut() else {
        return;
    };
    nulls(fields, &["_meta"]);
    fields.entry("ttlMs").or_insert(0.into());
    fields.entry("cacheScope").or_insert("private".into());
    fields.entry("resultType").or_insert("complete".into());
    let contents = fields.get_mut("contents").and_then(Value::as_array_mut);
    for content in contents.into_iter().flatten() {
        model(Some(content), &["_meta", "mimeType"]);
    }
}

fn model(value: Option<&mut Value>, names: &[&str]) {
    if let Some(fields) = value.and_then(Value::as_object_mut) {
        nulls(fields, names);
    }
}

fn nulls(fields: &mut Map<String, Value>, names: &[&str]) {
    for name in names {
        fields.entry(*name).or_insert(Value::Null);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn unset_fields_get_pythons_defaults_and_set_fields_stay() {
        let mut result = json!({
            "isError": true,
            "resultType": "fixture",
            "content": [
                {"type": "text", "text": "a", "annotations": {"priority": 0.5}},
                {"type": "resource", "resource": {"uri": "fixture://a", "text": "b"}},
                {"type": "resource_link", "uri": "fixture://c", "name": "c", "size": 3,
                 "icons": [{"src": "fixture://d", "theme": "dark"}]},
            ],
        });
        fill(&mut result);
        assert_eq!(
            result,
            json!({
                "_meta": null,
                "structuredContent": null,
                "isError": true,
                "resultType": "fixture",
                "content": [
                    {"type": "text", "text": "a", "_meta": null,
                     "annotations": {"audience": null, "priority": 0.5, "lastModified": null}},
                    {"type": "resource", "_meta": null, "annotations": null,
                     "resource": {"uri": "fixture://a", "text": "b", "_meta": null,
                                  "mimeType": null}},
                    {"type": "resource_link", "uri": "fixture://c", "name": "c", "size": 3,
                     "_meta": null, "annotations": null, "title": null, "description": null,
                     "mimeType": null,
                     "icons": [{"src": "fixture://d", "theme": "dark", "mimeType": null,
                                "sizes": null}]},
                ],
            })
        );

        let mut empty = json!({"content": []});
        fill(&mut empty);
        assert_eq!(
            empty,
            json!({"_meta": null, "structuredContent": null, "isError": false,
                   "resultType": "complete", "content": []})
        );
    }

    #[test]
    fn unset_resource_fields_get_pythons_defaults_and_set_fields_stay() {
        let mut result = json!({
            "_meta": {"m": null},
            "ttlMs": 5,
            "cacheScope": "public",
            "resultType": "fixture",
            "contents": [
                {"uri": "fixture://a", "blob": "AA==", "mimeType": "x/y", "_meta": {"k": 1}},
                {"uri": "fixture://b", "text": "b"},
            ],
        });
        fill_resource(&mut result);
        assert_eq!(
            result,
            json!({
                "_meta": {"m": null},
                "ttlMs": 5,
                "cacheScope": "public",
                "resultType": "fixture",
                "contents": [
                    {"uri": "fixture://a", "blob": "AA==", "mimeType": "x/y", "_meta": {"k": 1}},
                    {"uri": "fixture://b", "text": "b", "mimeType": null, "_meta": null},
                ],
            })
        );

        let mut empty = json!({"contents": []});
        fill_resource(&mut empty);
        assert_eq!(
            empty,
            json!({"_meta": null, "ttlMs": 0, "cacheScope": "private",
                   "resultType": "complete", "contents": []})
        );
    }
}
