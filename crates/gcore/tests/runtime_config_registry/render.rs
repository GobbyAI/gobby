use std::collections::BTreeSet;
use std::fmt::Write;

use gobby_core::json::{COMPACT, Json, Style, dumps, quote};

use super::source::{JsonExt, Registry, fields, key, placeholders, references};

fn compact(value: &Json) -> String {
    dumps(
        value,
        Style {
            ensure_ascii: false,
            ..COMPACT
        },
    )
    .expect("configuration values are JSON")
}

pub fn web_codec_vectors(_registry: &Registry) -> anyhow::Result<String> {
    Ok(String::new())
}

fn select(value: &Json, keys: &[&str]) -> Vec<(String, Json)> {
    keys.iter()
        .filter_map(|key| value.get(key).map(|item| ((*key).into(), item.clone())))
        .collect()
}

fn write_pretty(value: &Json, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    match value {
        Json::Object(items) if !items.is_empty() => {
            let mut sorted: Vec<_> = items.iter().collect();
            sorted.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            out.push_str("{\n");
            for (index, (key, item)) in sorted.iter().enumerate() {
                write!(out, "{indent}  {}: ", quote(key, false)).expect("write to string");
                write_pretty(item, depth + 1, out);
                out.push_str(if index + 1 == sorted.len() {
                    "\n"
                } else {
                    ",\n"
                });
            }
            write!(out, "{indent}}}").expect("write to string");
        }
        Json::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                write!(out, "{indent}  ").expect("write to string");
                write_pretty(item, depth + 1, out);
                out.push_str(if index + 1 == items.len() {
                    "\n"
                } else {
                    ",\n"
                });
            }
            write!(out, "{indent}]").expect("write to string");
        }
        _ => out.push_str(&compact(value)),
    }
}

pub fn contract(registry: &Registry) -> String {
    let mut exact = Vec::new();
    let mut patterns = Vec::new();
    for entry in registry.by_key() {
        if !matches!(entry.at("visibility").text(), "public" | "machine")
            && !entry.at("machineExport").flag()
        {
            continue;
        }
        let pattern = entry.at("pattern").flag();
        let mut row = select(
            entry,
            &[
                "activation",
                "default",
                "description",
                "machineExport",
                "namespace",
                "secrecy",
                "visibility",
            ],
        );
        // Python projects the candidate-list type alias as a string union.
        let contract_type = entry
            .get("contractType")
            .unwrap_or_else(|| entry.at("type"));
        row.push(("type".into(), contract_type.clone()));
        row.push((
            (if pattern { "pattern" } else { "key" }).into(),
            entry.at("key").clone(),
        ));
        row.push((
            "daemonKey".into(),
            Json::Bool(*entry.at("sourcePath") != Json::Null),
        ));
        if !fields(entry).is_empty() {
            let metadata = fields(entry)
                .iter()
                .map(|field| {
                    (
                        field.at("name").text().into(),
                        Json::Object(select(field, &["default", "identity", "secrecy", "type"])),
                    )
                })
                .collect();
            row.push(("fields".into(), Json::Object(metadata)));
        }
        if !references(entry).is_empty() {
            let identity = fields(entry)
                .iter()
                .find(|field| field.at("identity").flag())
                .expect("validated identity");
            row.push(("identityField".into(), identity.at("name").clone()));
        }
        if pattern { &mut patterns } else { &mut exact }.push(Json::Object(row));
    }
    let mut root = select(&registry.root, &["version", "codec", "removedKeys"]);
    root.extend([
        ("exactKeys".into(), Json::Array(exact)),
        ("patterns".into(), Json::Array(patterns)),
    ]);
    let mut output = String::new();
    write_pretty(&Json::Object(root), 0, &mut output);
    output.push('\n');
    output
}

fn collect_functions<'a>(value: &'a Json, ids: &mut BTreeSet<&'a str>) {
    match value {
        Json::Object(items) => {
            if value.get("type").is_some_and(
                |kind| matches!(kind, Json::Str(name) if name.starts_with("function-")),
            ) {
                ids.insert(value.at("function").text());
            }
            for (_, child) in items {
                collect_functions(child, ids);
            }
        }
        Json::Array(items) => items.iter().for_each(|child| collect_functions(child, ids)),
        _ => {}
    }
}

fn write_rows(output: &mut String, indent: &str, separator: &str, name: &str, rows: &[Json]) {
    writeln!(output, "{indent}{}{separator}[", quote(name, false)).expect("write to string");
    for (index, row) in rows.iter().enumerate() {
        let comma = if index + 1 == rows.len() { "" } else { "," };
        writeln!(output, "{indent}  {}{comma}", compact(row)).expect("write to string");
    }
    write!(output, "{indent}]").expect("write to string");
}

pub fn carrier(registry: &Registry) -> String {
    let mut entries: Vec<_> = registry.entries().iter().collect();
    entries.sort_unstable_by_key(|entry| entry.at("seq").index());
    let mut ids = BTreeSet::new();
    let candidate = registry.root.at("candidate");
    collect_functions(candidate, &mut ids);
    let rows: Vec<_> = entries
        .into_iter()
        .map(|entry| {
            let mut row = select(
                entry,
                &[
                    "key",
                    "pattern",
                    "visibility",
                    "activation",
                    "secrecy",
                    "sourcePath",
                ],
            );
            row.push((
                "placeholders".into(),
                Json::Array(
                    placeholders(key(entry))
                        .map(|name| Json::Str(name.into()))
                        .collect(),
                ),
            ));
            row.push(("referenceFields".into(), Json::Array(references(entry))));
            row.push(("schema".into(), entry.at("schema").clone()));
            row.push((
                "fields".into(),
                Json::Array(
                    fields(entry)
                        .iter()
                        .map(|field| Json::Object(select(field, &["name", "secrecy", "schema"])))
                        .collect(),
                ),
            ));
            collect_functions(entry.at("schema"), &mut ids);
            for field in fields(entry) {
                collect_functions(field.at("schema"), &mut ids);
            }
            Json::Object(row)
        })
        .collect();
    let mut output = String::from("{\n");
    for name in ["pydantic", "pydanticCore"] {
        writeln!(
            output,
            "{}:{},",
            quote(name, false),
            compact(registry.root.at(name))
        )
        .expect("write to string");
    }
    write_rows(&mut output, "", ":", "specs", &rows);
    let functions = Json::Array(ids.into_iter().map(|id| Json::Str(id.into())).collect());
    writeln!(
        output,
        ",\n\"candidate\":{},\n\"functions\":{}\n}}",
        compact(candidate),
        compact(&functions)
    )
    .expect("write to string");
    output
}

pub fn registry(registry: &Registry) -> String {
    let mut output = String::from("{\n");
    for name in [
        "version",
        "codec",
        "removedKeys",
        "invalidText",
        "bootstrapPaths",
        "pydantic",
        "pydanticCore",
        "candidate",
    ] {
        writeln!(
            output,
            "  {}: {},",
            quote(name, false),
            compact(registry.root.at(name))
        )
        .expect("write to string");
    }
    let entries: Vec<_> = registry
        .by_key()
        .into_iter()
        .map(|row| {
            let mut members = row.members().to_vec();
            members.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            Json::Object(members)
        })
        .collect();
    write_rows(&mut output, "  ", ": ", "entries", &entries);
    output.push_str("\n}\n");
    output
}
