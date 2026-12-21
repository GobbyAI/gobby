//! The startup checks [`super::load_manifest`] applies, with the same rules and refusal text as
//! the Python loader (`tests/contracts/corpus_v3.py` `load_manifest`, `_check_startup` and
//! `_check_startup_entry`).
//!
//! Rust checks the manifest shape around each entry: `groups` maps declared families to objects
//! of named groups, `startup` appears only in schema 3 and is keyed by declared families, and
//! every group or startup entry is an object with only the startup keys. Inside an entry it
//! checks the config block and harness startup keys. The secrets, channels, definitions, MCP
//! servers, git histories and SQL seed checks live in the Python loader alone.
//!
//! A startup config value is a scalar, or a list on a key the config registry types as a list
//! (`crates/gcore/assets/config/runtime_config_contract.json`, which the registry generates).
//! A list on a key whose items declare fields holds objects with only those fields, each of its
//! declared JSON type, and no string stands in for another type. A refusal returns the detail
//! Python prints after the manifest label, so both loaders refuse with the same text
//! (`tests/contracts/startup_config_vectors.json`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::{Map, Value};

/// The declared fields of each config key the registry types as a list of objects.
type ListFields = BTreeMap<String, Map<String, Value>>;

/// The keys a group or startup entry may carry (Python `STARTUP_KEYS`). The shared vectors pin
/// one admitted entry with every key, and the Python test checks that entry against its own set.
const STARTUP_KEYS: [&str; 19] = [
    "config",
    "channels",
    "secrets",
    "definitions",
    "mcp_servers",
    "break_glass",
    "git_histories",
    "sql",
    "keep_cors_origins",
    "synthetic_only",
    "stubs",
    "qdrant",
    "startup_git",
    "loopback_fakes",
    "engines",
    "fake_agents",
    "mcp_fixtures",
    "code_index_project",
    "files_home_files",
];

/// Checks the groups and startup blocks of `manifest`, returning the refusal detail.
///
/// The groups map is checked first, then each group's additions under the label
/// `<family>/<group>`, then the startup block and each family's entry, in the order the Python
/// loader checks them.
pub(super) fn check_startup(manifest: &Value) -> Result<(), String> {
    let declared = |family: &str| {
        manifest
            .get("families")
            .and_then(Value::as_object)
            .is_some_and(|families| families.contains_key(family))
    };
    if let Some(groups) = manifest.get("groups") {
        let groups = groups
            .as_object()
            .filter(|groups| {
                groups
                    .iter()
                    .all(|(family, named)| declared(family) && named.is_object())
            })
            .ok_or_else(|| "groups must map manifest families to named groups".to_owned())?;
        for (family, named) in groups {
            for (group, additions) in named.as_object().into_iter().flatten() {
                check_entry(additions, &format!("{family}/{group}"))?;
            }
        }
    }
    let Some(startup) = manifest.get("startup") else {
        return Ok(());
    };
    if manifest.get("schema_version").and_then(Value::as_u64) != Some(3) {
        return Err("startup is valid only in schema 3".to_owned());
    }
    let startup = startup
        .as_object()
        .ok_or_else(|| "startup must be an object keyed by family".to_owned())?;
    for (family, entry) in startup {
        if !declared(family) {
            return Err(format!(
                "startup names family '{family}', which the manifest does not declare"
            ));
        }
        check_entry(entry, family)?;
    }
    Ok(())
}

/// Checks one group or startup entry: an object with only the startup keys, then its config.
fn check_entry(entry: &Value, family: &str) -> Result<(), String> {
    let entry = entry
        .as_object()
        .ok_or_else(|| format!("startup '{family}' must be an object"))?;
    if let Some(unknown) = entry
        .keys()
        .filter(|key| !STARTUP_KEYS.contains(&key.as_str()))
        .min()
    {
        return Err(format!("startup '{family}' has unknown key '{unknown}'"));
    }
    check_harness(entry).map_err(|detail| format!("startup '{family}': {detail}"))?;
    let Some(config) = entry.get("config") else {
        return Ok(());
    };
    let fields = registry_list_fields();
    let admitted = config.as_object().is_some_and(|config| {
        config
            .iter()
            .all(|(key, value)| is_config_value(fields, key, value))
    });
    if !admitted {
        return Err(format!(
            "startup '{family}' config maps keys to scalar values or lists of strings"
        ));
    }
    for (key, value) in config.as_object().into_iter().flatten() {
        let (Some(declared), Some(items)) = (fields.get(key), value.as_array()) else {
            continue;
        };
        if let Some(index) = items.iter().position(|item| !item_shaped(declared, item)) {
            return Err(format!(
                "startup '{family}' config '{key}' item {index} must be an object with the fields \
                 the config registry declares"
            ));
        }
    }
    Ok(())
}

/// Checks the harness keys in the order Python `harness_startup_problem`
/// (`tests/contracts/catalog/harness_startup.py`) checks them.
fn check_harness(entry: &Map<String, Value>) -> Result<(), String> {
    if let Some(stubs) = entry.get("stubs") {
        check_stubs(stubs)?;
    }
    if let Some(qdrant) = entry.get("qdrant") {
        check_qdrant(qdrant)?;
        if entry
            .get("config")
            .and_then(Value::as_object)
            .is_some_and(|config| config.contains_key("databases.qdrant.url"))
        {
            return Err(
                "a qdrant entry's config names no databases.qdrant.url: the harness sets it".into(),
            );
        }
        let engines = entry.get("engines").and_then(Value::as_object);
        if engines.is_some_and(|engines| {
            ["memory", "code_index"]
                .iter()
                .any(|switch| engines.get(*switch) == Some(&Value::Bool(true)))
        }) {
            return Err(
                "a qdrant startup fixture cannot be combined with memory or code_index engines"
                    .into(),
            );
        }
    }
    if entry.contains_key("startup_git") {
        check_startup_git(entry)?;
    }
    if let Some(fakes) = entry.get("loopback_fakes") {
        check_fakes(fakes)?;
    }
    Ok(())
}

/// A qdrant fixture: `{collections?, aliases?}`, collections mapping names to positive
/// dimensions and aliases mapping names to declared collections.
fn check_qdrant(fixture: &Value) -> Result<(), String> {
    let fixture = fixture.as_object().ok_or("qdrant must be an object")?;
    if fixture
        .keys()
        .any(|key| !matches!(key.as_str(), "collections" | "aliases"))
    {
        return Err("qdrant has unknown options".into());
    }
    let empty = Map::new();
    let collections = match fixture.get("collections") {
        None => &empty,
        Some(collections) => collections
            .as_object()
            .ok_or("qdrant collections must map names to dimensions")?,
    };
    for (name, dimension) in collections {
        if !qdrant_name(name) {
            return Err(format!(
                "invalid qdrant collection name {}",
                python_string_repr(name)
            ));
        }
        if !dimension.as_u64().is_some_and(|dimension| dimension > 0) {
            return Err(format!(
                "qdrant collection {} needs a positive integer dimension",
                python_string_repr(name)
            ));
        }
    }
    let aliases = match fixture.get("aliases") {
        None => &empty,
        Some(aliases) => aliases
            .as_object()
            .ok_or("qdrant aliases must map names to declared collections")?,
    };
    for (alias, target) in aliases {
        let quoted = python_string_repr(alias);
        if !qdrant_name(alias) {
            return Err(format!("invalid qdrant alias name {quoted}"));
        }
        if collections.contains_key(alias) {
            return Err(format!("qdrant alias {quoted} conflicts with a collection"));
        }
        if !target
            .as_str()
            .is_some_and(|target| collections.contains_key(target))
        {
            return Err(format!(
                "qdrant alias {quoted} targets missing collection {}",
                python_repr(target)
            ));
        }
    }
    Ok(())
}

/// A Qdrant collection or alias name: a plain name, optionally `@` and a second plain name.
fn qdrant_name(name: &str) -> bool {
    let mut parts = name.splitn(2, '@');
    parts.next().is_some_and(plain_name) && parts.next().is_none_or(plain_name)
}

fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// A startup checkout: `{history, detach?, staged?}`, its history a declared `git_histories`
/// entry when the entry declares any.
fn check_startup_git(entry: &Map<String, Value>) -> Result<(), String> {
    const UNDECLARED: &str = "startup_git history must name a declared git_histories entry";
    let seed = entry
        .get("startup_git")
        .and_then(Value::as_object)
        .filter(|seed| {
            seed.keys()
                .all(|key| matches!(key.as_str(), "history" | "detach" | "staged"))
        })
        .ok_or("startup_git needs a history and can specify detach and staged files")?;
    let name = seed
        .get("history")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or(UNDECLARED)?;
    if let Some(histories) = entry.get("git_histories")
        && !histories
            .as_object()
            .is_some_and(|histories| histories.contains_key(name))
    {
        return Err(UNDECLARED.into());
    }
    if !seed.get("detach").is_none_or(Value::is_boolean) {
        return Err("startup_git detach must be a boolean".into());
    }
    if !seed.get("staged").is_none_or(|staged| {
        staged
            .as_object()
            .is_some_and(|staged| staged.values().all(Value::is_string))
    }) {
        return Err("startup_git staged files must map paths to text".into());
    }
    Ok(())
}

fn check_stubs(stubs: &Value) -> Result<(), String> {
    let stubs = stubs.as_array().ok_or("stubs must be a list")?;
    for stub in stubs {
        let stub = object_with_keys(stub, &["name", "replies"])
            .filter(|stub| stub.len() == 2)
            .ok_or("a stub names exactly name and replies")?;
        let name = stub
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or("a stub name is a non-empty string")?;
        let replies = stub
            .get("replies")
            .and_then(Value::as_array)
            .filter(|replies| !replies.is_empty())
            .ok_or_else(|| format!("stub {name} needs a non-empty replies list"))?;
        for reply in replies {
            check_stub_reply(reply).map_err(|detail| format!("stub {name}: {detail}"))?;
        }
    }
    Ok(())
}

fn check_stub_reply(reply: &Value) -> Result<(), String> {
    let reply = object_with_keys(reply, &["argv", "exit_code", "stderr", "stdio", "stdout"])
        .ok_or("a stub reply names only ['argv', 'exit_code', 'stderr', 'stdio', 'stdout']")?;
    if let Some(argv) = reply.get("argv")
        && !argv.is_null()
        && !argv
            .as_array()
            .is_some_and(|args| args.iter().all(Value::is_string))
    {
        return Err("a stub reply argv is a list of strings or null".into());
    }
    if !["stdout", "stderr"]
        .iter()
        .all(|key| reply.get(*key).is_none_or(Value::is_string))
    {
        return Err("a stub reply stdout and stderr are strings".into());
    }
    if !reply.get("exit_code").is_none_or(json_integer) {
        return Err("a stub reply exit_code is an integer".into());
    }
    if let Some(stdio) = reply.get("stdio") {
        check_stdio(stdio)?;
    }
    Ok(())
}

/// The placeholder a stdio step writes for the id its request carried (Python `STDIO_ID`).
const STDIO_ID: &str = "@stdio_id@";

/// A stub reply's stdio dialogue (Python `stdio_problem`, `tests/contracts/catalog/fakes/stubs.py`).
fn check_stdio(stdio: &Value) -> Result<(), String> {
    let steps = stdio
        .as_array()
        .filter(|steps| !steps.is_empty())
        .ok_or("stdio is a non-empty list of steps")?;
    for (index, step) in steps.iter().enumerate() {
        check_stdio_step(step).map_err(|problem| format!("stdio step {} {problem}", index + 1))?;
    }
    Ok(())
}

fn check_stdio_step(step: &Value) -> Result<(), String> {
    let step = step.as_object().ok_or("is not an object")?;
    let mut unknown: Vec<&String> = step
        .keys()
        .filter(|key| !matches!(key.as_str(), "match" | "id" | "write"))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        let quoted: Vec<String> = unknown.iter().map(|key| python_string_repr(key)).collect();
        return Err(format!("has unknown keys [{}]", quoted.join(", ")));
    }
    let matched = step
        .get("match")
        .and_then(Value::as_object)
        .filter(|matched| !matched.is_empty())
        .ok_or("names a non-empty match")?;
    if !matched.values().all(Value::is_string) {
        return Err("matches string keys to string values".into());
    }
    if step
        .get("id")
        .is_some_and(|id| !id.as_str().is_some_and(|id| !id.is_empty()))
    {
        return Err("id is a non-empty string".into());
    }
    let writes = step
        .get("write")
        .and_then(Value::as_array)
        .filter(|writes| writes.iter().all(Value::is_object))
        .ok_or("writes a list of JSON objects")?;
    if !step.contains_key("id") && writes.iter().any(holds_stdio_id) {
        return Err("writes the id but names none".into());
    }
    Ok(())
}

/// Whether any string in `value`, key or value, is exactly [`STDIO_ID`].
fn holds_stdio_id(value: &Value) -> bool {
    match value {
        Value::String(text) => text == STDIO_ID,
        Value::Array(items) => items.iter().any(holds_stdio_id),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key == STDIO_ID || holds_stdio_id(value)),
        _ => false,
    }
}

/// A loopback fake's `down_until_stub`: the stub call that brings the fake up.
fn check_stub_trigger(trigger: &Value) -> Result<(), &'static str> {
    let trigger = object_with_keys(trigger, &["name", "argv"])
        .filter(|trigger| trigger.len() == 2)
        .ok_or("down_until_stub names exactly name and argv")?;
    if !trigger
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty())
    {
        return Err("down_until_stub needs a non-empty stub name");
    }
    if !trigger
        .get("argv")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .all(|arg| arg.as_str().is_some_and(|arg| !arg.contains('\0')))
        })
    {
        return Err("down_until_stub argv must be a list of strings without NULs");
    }
    Ok(())
}

/// The ports a loopback fake may not bind (Python `_RESERVED_LOOPBACK_PORTS`): the Qdrant
/// fake's forbidden ports, then the Ollama and test Redis ports.
const RESERVED_LOOPBACK_PORTS: [u64; 15] = [
    6333, 6334, 26333, 60891, 60892, 60893, 60894, 60895, 60896, 60897, 60898, 60899, 60900, 11434,
    26379,
];

fn check_fakes(fakes: &Value) -> Result<(), String> {
    let fakes = fakes
        .as_object()
        .ok_or("loopback_fakes must be an object keyed by fake name")?;
    for (name, fake) in fakes {
        if !plain_name(name) {
            return Err(format!(
                "loopback fake name {} is not a plain name",
                python_string_repr(name)
            ));
        }
        let fake = object_with_keys(fake, &["port", "replies", "down_until_stub"])
            .filter(|fake| fake.contains_key("replies"))
            .ok_or_else(|| {
                format!(
                    "loopback fake {name} names replies and optionally port and down_until_stub"
                )
            })?;
        if let Some(trigger) = fake.get("down_until_stub") {
            check_stub_trigger(trigger)
                .map_err(|detail| format!("loopback fake {name}: {detail}"))?;
        }
        let port = match fake.get("port") {
            None => 0,
            Some(port) => port
                .as_u64()
                .filter(|port| u16::try_from(*port).is_ok())
                .ok_or_else(|| format!("loopback fake {name} port is an integer port number"))?,
        };
        if RESERVED_LOOPBACK_PORTS.contains(&port) {
            return Err(format!(
                "loopback fake {name} port {port} is reserved for a service"
            ));
        }
        let replies = fake
            .get("replies")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("loopback fake {name} replies must be a list"))?;
        for reply in replies {
            check_fake_reply(reply).map_err(|detail| format!("loopback fake {name}: {detail}"))?;
        }
    }
    Ok(())
}

/// The longest pace a fake reply may carry (Python `MAX_FAKE_REPLY_DELAY_MS`), as the shared
/// `fake_reply_pacing_vectors.json` bounds it.
const MAX_FAKE_REPLY_DELAY_MS: u64 = 60_000;

fn check_fake_reply(reply: &Value) -> Result<(), &'static str> {
    let reply = object_with_keys(
        reply,
        &[
            "before_case",
            "body",
            "delay_ms",
            "headers",
            "hold",
            "method",
            "path",
            "status",
        ],
    )
    .ok_or(
        "a fake reply names only ['before_case', 'body', 'delay_ms', 'headers', 'hold', 'method', \
         'path', 'status']",
    )?;
    let path = reply
        .get("path")
        .and_then(Value::as_str)
        .filter(|_| reply.get("method").is_some_and(Value::is_string))
        .ok_or("a fake reply names its method and path as strings")?;
    if !path.starts_with('/') {
        return Err("a fake reply path starts with /");
    }
    if !reply.get("status").is_none_or(json_integer) {
        return Err("a fake reply status is an integer");
    }
    if !reply.get("hold").is_none_or(Value::is_boolean) {
        return Err("a fake reply hold is a boolean");
    }
    if !reply.get("before_case").is_none_or(Value::is_boolean) {
        return Err("a fake reply before_case is a boolean");
    }
    if !reply.get("delay_ms").is_none_or(|delay| {
        delay
            .as_u64()
            .is_some_and(|ms| ms <= MAX_FAKE_REPLY_DELAY_MS)
    }) {
        return Err("a fake reply delay_ms is a non-negative integer of at most 60000");
    }
    if !reply.get("headers").is_none_or(|headers| {
        headers
            .as_object()
            .is_some_and(|headers| headers.values().all(Value::is_string))
    }) {
        return Err("a fake reply headers map strings to strings");
    }
    Ok(())
}

fn object_with_keys<'a>(value: &'a Value, allowed: &[&str]) -> Option<&'a Map<String, Value>> {
    value
        .as_object()
        .filter(|object| object.keys().all(|key| allowed.contains(&key.as_str())))
}

/// Python's `repr` of a decoded JSON value.
fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => python_string_repr(text),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(entries) => {
            let entries: Vec<String> = entries
                .iter()
                .map(|(key, value)| format!("{}: {}", python_string_repr(key), python_repr(value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        Value::Number(number) => number.to_string(),
    }
}

fn json_integer(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

fn python_string_repr(value: &str) -> String {
    static PRINTABLE: OnceLock<Option<fancy_regex::Regex>> = OnceLock::new();
    let printable = PRINTABLE.get_or_init(|| fancy_regex::Regex::new(r"^[^\p{C}\p{Z}]$").ok());
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let is_printable = |c: char| {
        c == ' '
            || printable
                .as_ref()
                .is_some_and(|re| matches!(re.is_match(c.encode_utf8(&mut [0; 4])), Ok(true)))
    };
    let mut result = String::from(quote);
    for character in value.chars() {
        match character {
            '\t' => result.push_str("\\t"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            c if c == quote || c == '\\' => {
                result.push('\\');
                result.push(c);
            }
            c if is_printable(c) => result.push(c),
            c if u32::from(c) <= 0xff => result.push_str(&format!("\\x{:02x}", u32::from(c))),
            c if u32::from(c) <= 0xffff => result.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => result.push_str(&format!("\\U{:08x}", u32::from(c))),
        }
    }
    result.push(quote);
    result
}

/// A startup config value: a scalar, a list of strings, or a list on a fielded list key.
fn is_config_value(fields: &ListFields, key: &str, value: &Value) -> bool {
    match value {
        Value::Array(items) => fields.contains_key(key) || items.iter().all(Value::is_string),
        Value::String(_) | Value::Number(_) | Value::Bool(_) => true,
        Value::Null | Value::Object(_) => false,
    }
}

/// One list item: an object with only declared fields, every field without a default, and each
/// value of its declared JSON type.
fn item_shaped(declared: &Map<String, Value>, item: &Value) -> bool {
    let Some(item) = item.as_object() else {
        return false;
    };
    let required = declared
        .iter()
        .filter(|(_, spec)| spec.get("default").is_none())
        .all(|(name, _)| item.contains_key(name));
    required
        && item.iter().all(|(name, value)| {
            declared
                .get(name)
                .is_some_and(|spec| json_typed(value, &spec["type"]))
        })
}

/// Whether `value` has the declared JSON type (or one of a declared list), with no coercion.
fn json_typed(value: &Value, declared: &Value) -> bool {
    let names: Vec<&str> = match declared {
        Value::String(name) => vec![name.as_str()],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    names.into_iter().any(|name| match name {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => false,
    })
}

/// The registry's fielded list keys, read once from the generated config contract.
fn registry_list_fields() -> &'static ListFields {
    static FIELDS: OnceLock<ListFields> = OnceLock::new();
    FIELDS.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../gcore/assets/config/runtime_config_contract.json");
        let text = std::fs::read(&path).expect("read the runtime config contract");
        let contract: Value = serde_json::from_slice(&text).expect("parse the config contract");
        contract["exactKeys"]
            .as_array()
            .expect("the config contract lists exactKeys")
            .iter()
            .filter(|row| row["type"] == "array")
            .filter_map(|row| {
                let key = row["key"].as_str()?;
                Some((key.to_owned(), row.get("fields")?.as_object()?.clone()))
            })
            .collect()
    })
}

#[cfg(test)]
#[path = "corpus_startup_tests.rs"]
mod tests;
