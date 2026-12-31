use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use gobby_core::provider_hook_config::{contains_gobby_hook, is_stale_generated_path};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use toml_edit::{value, DocumentMut, Item, Table, TableLike};

use super::files::publish;

type Object = Map<String, Value>;

pub(super) struct Edit {
    path: PathBuf,
    original: String,
    document: DocumentMut,
}

impl Edit {
    fn read(path: &Path) -> Result<Self> {
        let original = match fs::metadata(path) {
            Ok(metadata) => {
                ensure!(metadata.is_file(), "provider TOML must be a regular file");
                fs::read_to_string(path)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path: path.to_owned(),
            document: original.parse()?,
            original,
        })
    }

    pub(super) fn commit(self) -> Result<()> {
        let rendered = self.document.to_string();
        if rendered != self.original {
            publish(&self.path, rendered.as_bytes(), true)?;
        }
        Ok(())
    }
}

fn table<'a>(parent: &'a mut dyn TableLike, name: &str) -> Result<&'a mut dyn TableLike> {
    if !parent.contains_key(name) {
        parent.insert(name, Item::Table(Table::new()));
    }
    parent
        .get_mut(name)
        .and_then(Item::as_table_like_mut)
        .context("provider TOML section must be a table")
}

pub(super) fn grok(path: &Path) -> Result<Edit> {
    let mut edit = Edit::read(path)?;
    let compat = table(edit.document.as_table_mut(), "compat")?;
    let claude = table(compat, "claude")?;
    if claude.get("hooks").and_then(Item::as_bool) != Some(false) {
        claude.insert("hooks", value(false));
    }
    Ok(edit)
}

pub(super) fn codex(
    path: &Path,
    hook_path: &Path,
    before: &Object,
    after: &Object,
    home: &Path,
    installing: bool,
) -> Result<Edit> {
    let mut edit = Edit::read(path)?;
    let old = trust_entries(hook_path, before)?;
    if installing {
        let features = table(edit.document.as_table_mut(), "features")?;
        features.remove("codex_hooks");
        set_bool(features, "hooks", true);
        set_bool(features, "worktrees", false);
        let new = trust_entries(hook_path, after)?;
        let hooks = table(edit.document.as_table_mut(), "hooks")?;
        let state = table(hooks, "state")?;
        remove_stale_generated_trust(state, home);
        for key in old.keys().filter(|key| !new.contains_key(*key)) {
            state.remove(key);
        }
        for (key, hash) in new {
            let entry = table(state, &key)?;
            entry.remove("enabled");
            if entry.get("trusted_hash").and_then(Item::as_str) != Some(hash.as_str()) {
                entry.insert("trusted_hash", value(hash));
            }
        }
    } else {
        if let Some(features) = edit
            .document
            .get_mut("features")
            .and_then(Item::as_table_like_mut)
        {
            features.remove("hooks");
            features.remove("codex_hooks");
        }
        remove_trust(&mut edit.document, &old);
    }
    Ok(edit)
}

fn set_bool(table: &mut dyn TableLike, key: &str, setting: bool) {
    if table.get(key).and_then(Item::as_bool) != Some(setting) {
        table.insert(key, value(setting));
    }
}

fn remove_stale_generated_trust(state: &mut dyn TableLike, home: &Path) {
    let mut stale_files = HashMap::new();
    let stale_keys: Vec<_> = state
        .iter()
        .filter_map(|(key, _)| {
            let path = trust_key_path(key)?;
            let stale = stale_files
                .entry(path)
                .or_insert_with(|| is_stale_generated_path(Path::new(path), Some(home)));
            (*stale).then(|| key.to_owned())
        })
        .collect();
    for key in stale_keys {
        state.remove(&key);
    }
}

fn trust_key_path(key: &str) -> Option<&str> {
    let mut parts = key.rsplitn(4, ':');
    let (handler, group, event, path) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let is_index = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !is_index(handler) || !is_index(group) || !EVENTS.iter().any(|&(_, label, _)| label == event)
    {
        return None;
    }
    // Codex can carry a Windows identity in a config shared with this host.
    if path.starts_with("\\\\")
        || matches!(
            path.as_bytes(),
            [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\' | b'/', ..]
        )
    {
        return None;
    }
    Some(path)
}

fn remove_trust(document: &mut DocumentMut, old: &BTreeMap<String, String>) {
    let Some(hooks) = document.get_mut("hooks").and_then(Item::as_table_like_mut) else {
        return;
    };
    let Some(state) = hooks.get_mut("state").and_then(Item::as_table_like_mut) else {
        return;
    };
    for key in old.keys() {
        state.remove(key);
    }
    if state.is_empty() && !old.is_empty() {
        hooks.remove("state");
    }
    if hooks.is_empty() {
        document.remove("hooks");
    }
}

const EVENTS: &[(&str, &str, bool)] = &[
    ("PreToolUse", "pre_tool_use", true),
    ("PermissionRequest", "permission_request", true),
    ("PostToolUse", "post_tool_use", true),
    ("PreCompact", "pre_compact", true),
    ("PostCompact", "post_compact", true),
    ("SessionStart", "session_start", true),
    ("SubagentStart", "subagent_start", true),
    ("UserPromptSubmit", "user_prompt_submit", false),
    ("SubagentStop", "subagent_stop", true),
    ("Stop", "stop", false),
    ("Interrupt", "interrupt", false),
    ("SessionEnd", "session_end", false),
];

fn trust_entries(path: &Path, settings: &Object) -> Result<BTreeMap<String, String>> {
    let mut entries = BTreeMap::new();
    let Some(hooks) = settings.get("hooks").and_then(Value::as_object) else {
        return Ok(entries);
    };
    let path = path
        .to_str()
        .context("the loaded Codex hook path is not UTF-8")?;
    for &(event, label, includes_matcher) in EVENTS {
        let Some(groups) = hooks.get(event).and_then(Value::as_array) else {
            continue;
        };
        for (group_index, group) in groups.iter().enumerate() {
            let Some(handlers) = group["hooks"].as_array() else {
                continue;
            };
            for (handler_index, handler) in handlers.iter().enumerate() {
                if !contains_gobby_hook(handler) {
                    continue;
                }
                let matcher = group
                    .get("matcher")
                    .filter(|value| includes_matcher && !value.is_null());
                if let Some(hash) = normalized_hash(label, matcher, handler) {
                    entries.insert(
                        format!("{path}:{label}:{group_index}:{handler_index}"),
                        hash,
                    );
                }
            }
        }
    }
    Ok(entries)
}

fn normalized_hash(event: &str, matcher: Option<&Value>, handler: &Value) -> Option<String> {
    let command = handler.get("command")?;
    let command = match command {
        Value::String(command) => command.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Array(parts) => parts
            .iter()
            .map(|part| {
                part.as_str()
                    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            })
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    if command.is_empty() {
        return None;
    }
    let timeout = match &handler["timeout"] {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| n.try_into().ok())),
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
    .unwrap_or(600)
    .max(1);
    // Codex hashes compact JSON sorted by field name, including optional fields.
    let mut command = BTreeMap::from([
        ("async", json!(handler["async"].as_bool().unwrap_or(false))),
        ("command", json!(command)),
        ("timeout", json!(timeout)),
        ("type", json!("command")),
    ]);
    if let Some(message) = handler["statusMessage"].as_str() {
        command.insert("statusMessage", json!(message));
    }
    let mut identity = BTreeMap::from([("event_name", json!(event)), ("hooks", json!([command]))]);
    if let Some(matcher) = matcher {
        identity.insert("matcher", matcher.clone());
    }
    let encoded = serde_json::to_vec(&identity).ok()?;
    Some(format!("sha256:{:x}", Sha256::digest(encoded)))
}
