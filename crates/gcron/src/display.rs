use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use uuid::Uuid;

static MONITOR_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^monitor:(\d+)-(\d+)-([a-z]+)$").expect("valid monitor pattern"));

pub fn default_cron_display_name(
    name: &str,
    project_names: &BTreeMap<String, String>,
) -> Option<String> {
    let suffix = name.strip_prefix("gobby:")?;
    if let Some(parts) = MONITOR_NAME.captures(suffix) {
        return Some(format!(
            "Monitor tasks #{}–#{} ({})",
            &parts[1], &parts[2], &parts[3]
        ));
    }

    let mut segments = suffix.split(':').peekable();
    let mut words = Vec::new();
    let mut scopes = Vec::new();
    while let Some(segment) = segments.next() {
        let scope = if is_project_id(segment) {
            Some(segment)
        } else if segment == "project" && segments.peek().is_some_and(|next| is_project_id(next)) {
            segments.next()
        } else {
            None
        };
        if let Some(id) = scope {
            scopes.push(project_names.get(id).map_or(&id[..8], String::as_str));
        } else if !segment.is_empty() {
            words.push(segment.replace('-', " "));
        }
    }

    let joined = words.join(" ");
    let raw_label = joined.trim();
    let mut label = match raw_label.chars().next() {
        Some(first) => {
            let mut capitalized: String = first.to_uppercase().collect();
            capitalized.push_str(&raw_label[first.len_utf8()..]);
            capitalized
        }
        None => name.to_owned(),
    };
    if !scopes.is_empty() {
        label.push_str(" — ");
        label.push_str(&scopes.join(", "));
    }
    Some(label)
}

pub fn effective_cron_display_name(
    name: &str,
    stored: Option<&str>,
    project_names: &BTreeMap<String, String>,
) -> String {
    match stored.map(str::trim).filter(|value| !value.is_empty()) {
        Some(label) => label.to_owned(),
        None => default_cron_display_name(name, project_names).unwrap_or_else(|| name.to_owned()),
    }
}

fn is_project_id(value: &str) -> bool {
    value.len() == 36 && Uuid::try_parse(value).is_ok()
}
