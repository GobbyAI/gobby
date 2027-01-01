//! Hook ownership and JSON transformations shared by provider installers.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod codex;

pub use codex::{CODEX_EVENTS, codex_hook_hash, codex_trust_key_path};

/// The argument that identifies native hook commands installed by Gobby.
pub const GOBBY_OWNED: &str = "--gobby-owned";
const HOOK_PLACEHOLDER: &str = "__GOBBY_HOOK_COMMAND__";

/// Effective settings used when rendering provider hook templates.
#[derive(Debug, Deserialize, Serialize)]
pub struct ProviderHookSettings {
    pub provider_timeout: u64,
    pub hold_answer_margin_seconds: f64,
}

/// Substitute the native executable while preserving the template's hook flags.
pub fn rewrite_commands(node: &mut Value, prefix: &str, placeholder: &str) {
    match node {
        Value::Array(items) => {
            for item in items {
                rewrite_commands(item, prefix, placeholder);
            }
        }
        Value::Object(fields) => {
            for field in ["command", "cmd", "script"] {
                if let Some(Value::String(command)) = fields.get_mut(field) {
                    *command = rewrite_command(command, prefix, placeholder);
                }
            }
            for value in fields.values_mut() {
                rewrite_commands(value, prefix, placeholder);
            }
        }
        _ => {}
    }
}

fn rewrite_command(command: &str, prefix: &str, placeholder: &str) -> String {
    if command.trim() == HOOK_PLACEHOLDER {
        return placeholder.to_owned();
    }
    match command.split_once(GOBBY_OWNED) {
        Some((_, suffix)) => format!("{prefix}{suffix}"),
        None => command.to_owned(),
    }
}

/// Replace owned handlers and preserve user handlers and their group metadata.
pub fn merge_groups(existing: Option<Value>, managed: &[Value]) -> Vec<Value> {
    let existing = match existing {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(groups)) => groups,
        Some(other) => vec![other],
    };
    let mut merged = Vec::new();
    for group in existing {
        match group.get("hooks").and_then(Value::as_array) {
            Some(handlers) => {
                let kept: Vec<Value> = handlers
                    .iter()
                    .filter(|handler| !contains_gobby_hook(handler))
                    .cloned()
                    .collect();
                if kept.is_empty() {
                    continue;
                }
                let mut group = group;
                if let Value::Object(fields) = &mut group {
                    fields.insert("hooks".into(), Value::Array(kept));
                }
                merged.push(group);
            }
            None if !contains_gobby_hook(&group) => merged.push(group),
            None => {}
        }
    }
    merged.extend(managed.iter().cloned());
    merged
}

/// Check a hook handler or group for the native ownership marker.
pub fn contains_gobby_hook(node: &Value) -> bool {
    match node {
        Value::String(text) => text.contains(GOBBY_OWNED),
        Value::Array(items) => items.iter().any(contains_gobby_hook),
        Value::Object(fields) => {
            ["command", "cmd", "script"].iter().any(|field| {
                matches!(fields.get(*field), Some(Value::String(command)) if command.contains(GOBBY_OWNED))
            }) || fields
                .values()
                .any(|value| matches!(value, Value::Object(_) | Value::Array(_)) && contains_gobby_hook(value))
        }
        _ => false,
    }
}

/// Quote one argument in a provider's POSIX hook command.
pub fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// Identify deleted workspace paths eligible for provider trust cleanup.
pub fn is_stale_generated_path(path: &Path, home: Option<&Path>) -> bool {
    if path.exists() {
        return false;
    }
    let resolved = realpath(path);
    let mut roots = vec![std::env::temp_dir()];
    if let Some(home) = home {
        let gobby = home.join(".gobby");
        roots.push(gobby.join("worktrees"));
        roots.push(gobby.join("clones"));
    }
    if roots
        .iter()
        .any(|root| root.is_dir() && resolved.starts_with(realpath(root)))
    {
        return true;
    }
    [realpath(Path::new("/tmp")), PathBuf::from("/private/tmp")]
        .iter()
        .any(|tmp_root| {
            resolved.strip_prefix(tmp_root).is_ok_and(|rest| {
                rest.components()
                    .next()
                    .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with("gobby-"))
            })
        })
}

fn realpath(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(&existing) {
            return missing.iter().rev().fold(real, |acc, name| acc.join(name));
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_keeps_foreign_commands_and_flags() {
        assert_eq!(
            rewrite_command(
                "ghook --gobby-owned --cli=droid --type=Stop",
                "/x/ghook --gobby-owned",
                "p"
            ),
            "/x/ghook --gobby-owned --cli=droid --type=Stop"
        );
        assert_eq!(
            rewrite_command("/usr/bin/audit", "p", "p"),
            "/usr/bin/audit"
        );
        assert_eq!(shell_quote("/a b/ghook"), "'/a b/ghook'");
    }
}
