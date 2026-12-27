use std::collections::BTreeMap;
use std::fmt::Write as _;

use gobby_core::json::{COMPACT, Json, Style, dumps};

use super::{
    render,
    source::{JsonExt, Registry, fields, key, placeholders},
};

const DASH: &str = "—";
const SEPARATOR: &str = "| --- | --- | --- | --- | --- | --- | --- |\n";
const EXACT: &str =
    "| Key | Type | Default | Allowed values | Activation | Visibility | Description |\n";
const PATTERNS: &str =
    "| Pattern | Placeholders | Type | Allowed values | Activation | Visibility | Description |\n";

pub fn page(registry: &Registry) -> String {
    let contract = Json::parse(&render::contract(registry)).expect("rendered contract is JSON");
    let source: BTreeMap<_, _> = registry
        .entries()
        .iter()
        .map(|entry| (key(entry), entry))
        .collect();
    let mut namespaces: BTreeMap<&str, Vec<&Json>> = BTreeMap::new();
    for entry in contract.at("exactKeys").array() {
        namespaces
            .entry(entry.at("namespace").text())
            .or_default()
            .push(entry);
    }

    let mut output = String::from(
        "# Configuration key reference\n\n\
        This page is generated from `crates/gcore/assets/config/runtime_config_registry.json`. \
        Edit the registry and regenerate the page with \
        `UPDATE_GCORE_CONFIG_REGISTRY=1 cargo nextest run -p gobby-core --test runtime_config_registry`. \
        See the [configuration guide](./configuration.md) for configuration sources, \
        activation, and the HTTP API.\n\n## Exact keys\n",
    );
    for (namespace, entries) in namespaces {
        writeln!(output, "\n### {namespace}\n").expect("write Markdown to string");
        output.push_str(EXACT);
        output.push_str(SEPARATOR);
        for entry in entries {
            let name = entry.at("key").text();
            let fields = fields(source[name]);
            let values = allowed(source[name].at("schema"), fields, &[]);
            row(
                &mut output,
                [
                    code(name),
                    value_type(entry),
                    default(entry),
                    values,
                    entry.at("activation").text().into(),
                    entry.at("visibility").text().into(),
                    description(entry),
                ],
            );
        }
    }

    output.push_str("\n## Key patterns\n\n");
    output.push_str(PATTERNS);
    output.push_str(SEPARATOR);
    for entry in contract.at("patterns").array() {
        let name = entry.at("pattern").text();
        let parameters = placeholders(name).map(code).collect::<Vec<_>>().join(", ");
        let values = allowed(source[name].at("schema"), fields(source[name]), &[]);
        row(
            &mut output,
            [
                code(name),
                parameters,
                value_type(entry),
                values,
                entry.at("activation").text().into(),
                entry.at("visibility").text().into(),
                description(entry),
            ],
        );
    }
    output
}

fn row(output: &mut String, cells: [String; 7]) {
    for cell in cells {
        let cell = cell
            .lines()
            .collect::<Vec<_>>()
            .join(" ")
            .replace('|', "\\|");
        write!(output, "| {cell} ").expect("write Markdown to string");
    }
    output.push_str("|\n");
}

fn code(value: &str) -> String {
    let longest = value
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let needs_padding = value.starts_with('`')
        || value.ends_with('`')
        || (value.starts_with(' ') && value.ends_with(' ') && !value.trim_matches(' ').is_empty());
    let padding = if needs_padding { " " } else { "" };
    format!("{fence}{padding}{value}{padding}{fence}")
}

fn json_code(value: &Json) -> String {
    code(
        &dumps(
            value,
            Style {
                ensure_ascii: false,
                ..COMPACT
            },
        )
        .expect("configuration value is JSON"),
    )
}

fn default(entry: &Json) -> String {
    if entry.at("secrecy").text() != "none" {
        return "(secret reference)".into();
    }
    entry
        .get("default")
        .map_or_else(|| "(none)".into(), json_code)
}

fn value_type(entry: &Json) -> String {
    let kind = entry.at("type");
    if let Json::Array(types) = kind {
        return code(
            &types
                .iter()
                .map(JsonExt::text)
                .collect::<Vec<_>>()
                .join(" or "),
        );
    }
    code(kind.text())
}

fn description(entry: &Json) -> String {
    match entry.get("description") {
        Some(Json::Str(description)) => description.clone(),
        _ => DASH.into(),
    }
}

fn allowed(schema: &Json, fields: &[Json], definitions: &[Json]) -> String {
    let kind = schema.at("type").text();
    match kind {
        "definitions" => {
            return allowed(
                schema.at("schema"),
                fields,
                schema.at("definitions").array(),
            );
        }
        "definition-ref" => {
            let reference = schema.at("schema_ref");
            let target = definitions
                .iter()
                .find(|item| item.get("ref") == Some(reference))
                .expect("validated schema reference");
            return allowed(target, fields, definitions);
        }
        "default" => return allowed(schema.at("schema"), fields, definitions),
        "nullable" => {
            return format!(
                "{} or null",
                allowed(schema.at("schema"), fields, definitions)
            );
        }
        "function-before" | "function-after" | "function-wrap" | "function-plain" => {
            let constraints = schema
                .get("schema")
                .map_or_else(|| DASH.into(), |inner| allowed(inner, fields, definitions));
            return format!("{constraints} plus a custom validation rule");
        }
        _ => {}
    }

    let values = match kind {
        "literal" | "enum" => {
            let member = if kind == "literal" {
                "expected"
            } else {
                "members"
            };
            schema
                .at(member)
                .array()
                .iter()
                .map(json_code)
                .collect::<Vec<_>>()
                .join(", ")
        }
        "int" | "float" => constraints(
            schema,
            &[("ge", "≥"), ("gt", ">"), ("le", "≤"), ("lt", "<")],
        ),
        "str" => constraints(
            schema,
            &[
                ("min_length", "length ≥"),
                ("max_length", "length ≤"),
                ("pattern", "pattern"),
            ],
        ),
        "union" => schema
            .at("choices")
            .array()
            .iter()
            .map(|choice| allowed(choice.at("schema"), fields, definitions))
            .collect::<Vec<_>>()
            .join(" or "),
        "dict" | "model" | "dataclass" => fields
            .iter()
            .map(|field| code(field.at("name").text()))
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    };
    if values.is_empty() {
        DASH.into()
    } else {
        values
    }
}

fn constraints(schema: &Json, bounds: &[(&str, &str)]) -> String {
    bounds
        .iter()
        .filter_map(|(member, label)| {
            schema
                .get(member)
                .map(|value| format!("{label} {}", json_code(value)))
        })
        .collect::<Vec<_>>()
        .join(", ")
}
