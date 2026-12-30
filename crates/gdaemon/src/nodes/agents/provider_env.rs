//! Provider environment for a node launch: the port of the Python spawn environment layers
//! (`prepare_*_spawn`, `_apply_extra_env`, `merge_spawn_path`) and `apply_native_env_policy`.
use super::launch::LaunchContext;
use super::sandbox::runtime::SandboxLaunch;
use crate::node_commands::SpawnPayload;
use anyhow::Result;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Given to a CLI as the key of a model server without one, so that it does not use the user's
/// own sign-in there. It is no secret.
pub const NO_ENDPOINT_KEY: &str = "gobby-endpoint-without-key";

#[cfg(test)]
mod tests;

/// What the native host spawns with: the argv prefix that unsets denied ambient keys and
/// the Cargo wrapper, incremental and sccache keys, and the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEnv {
    pub argv_prefix: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// The inputs `build_env` reads besides the payload.
pub struct EnvInputs<'a> {
    pub cwd: &'a Path,
    pub gobby_home: &'a Path,
    pub front_door_url: &'a str,
    pub prompt_file: &'a Path,
    pub cache_env: &'a BTreeMap<String, String>,
    pub sandbox_launch: &'a SandboxLaunch,
    pub ambient: &'a BTreeMap<String, String>,
}

/// Keys a spawn's `extra_env` may not set: identity, terminal and cache names.
const RESERVED_EXTRA_ENV_KEYS: &[&str] = &[
    "GOBBY_DAEMON_URL",
    "GOBBY_SESSION_ID",
    "GOBBY_PARENT_SESSION_ID",
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_IS_SPAWNED_AGENT",
    "GOBBY_AGENT_API_TOKEN",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    "GOBBY_WORKFLOW_NAME",
    "GOBBY_PROJECT_ID",
    "GOBBY_AGENT_DEPTH",
    "GOBBY_MAX_AGENT_DEPTH",
    "GOBBY_PROMPT",
    "GOBBY_PROMPT_FILE",
    "GOBBY_TERMINAL_ID",
    "GOBBY_NODE_ID",
    "GOBBY_NODE_REF",
    "GOBBY_WORKSPACE_ID",
    "GOBBY_TAB_ID",
    "GOBBY_PANE_ID",
    "GOBBY_PANE_REF",
    "UV_CACHE_DIR",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "GOBBY_MACHINE_ID",
];

const UNIVERSAL_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "CLAUDE_CONFIG_DIR",
    "SSH_AUTH_SOCK",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
];

const MCP_TIMEOUT_VALUE: &str = "120000";
const MCP_CONNECT_TIMEOUT_MS_VALUE: &str = "60000";

/// Layers the identity, front door, prompt file, cache, `extra_env`, provider, sandbox and
/// provider endpoint variables, then applies the native env policy over `ambient`.
pub fn build_env(payload: &SpawnPayload, inputs: &EnvInputs<'_>) -> Result<ProviderEnv> {
    let cli = payload.provider.as_str();
    let mut env = inputs.cache_env.clone();
    insert_identity(&mut env, payload, inputs.front_door_url, inputs.prompt_file);
    apply_extra_env(&mut env, payload, inputs.gobby_home, inputs.ambient);
    if cli == "claude" {
        apply_claude_env(&mut env, inputs.cwd);
    }
    // The sandbox supplies run-owned additions such as the copied prompt and private caches.
    env.extend(inputs.sandbox_launch.env.clone());
    // The payload's endpoint wins over every layer above and over the daemon's own variables.
    apply_endpoint(&mut env, payload);
    apply_ambient(&mut env, cli, inputs.ambient);
    let mut denied = exec_removed_keys(cli, &env, inputs.ambient);
    if non_empty(&payload.api_base).is_some() {
        denied.extend(other_credentials(cli).iter().map(|key| (*key).to_string()));
    }
    let mut argv_prefix = vec!["/usr/bin/env".to_string()];
    for key in denied {
        env.remove(&key);
        argv_prefix.extend(["-u".to_string(), key]);
    }
    argv_prefix.push("--".to_string());
    for key in ["VIRTUAL_ENV", "VIRTUAL_ENV_PROMPT"] {
        env.insert(key.to_string(), String::new());
    }
    // Preserve the terminal host's legacy precedence, including the marker in gterminal/src/lib.rs.
    for (key, value) in [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("GTERM_ENV", "1"),
    ] {
        env.insert(key.into(), value.into());
    }
    Ok(ProviderEnv { argv_prefix, env })
}

/// The environment the sandbox policy is resolved from. It keeps the ambient values, so that the
/// policy can protect the paths they configure.
pub(super) fn policy_env(
    payload: &SpawnPayload,
    context: &LaunchContext,
    gobby_home: &Path,
    prompt_file: &Path,
) -> Result<BTreeMap<String, String>> {
    let mut env = context.ambient.clone();
    env.extend(context.cache_env.clone());
    insert_identity(&mut env, payload, &context.front_door_url, prompt_file);
    let extra_path = payload.extra_env.get("PATH");
    anyhow::ensure!(
        extra_path
            .into_iter()
            .chain(env.get("PATH"))
            .any(|path| path.split(':').any(|entry| !entry.is_empty())),
        "sandboxed spawn requires PATH"
    );
    if let Some(path) = extra_path {
        merge_spawn_path(&mut env, path, gobby_home, &context.ambient);
    }
    // The policy masks the key by its name and never sees its value.
    if non_empty(&payload.api_token).is_some()
        && let Some((_, key)) = endpoint_variables(&payload.provider)
    {
        env.entry(key.to_owned()).or_default();
    }
    Ok(env)
}

/// Python's `apply_native_env_policy` for a launch whose own variables are complete.
pub fn native_env_policy(
    cli: &str,
    mut env: BTreeMap<String, String>,
    ambient: &BTreeMap<String, String>,
) -> ProviderEnv {
    apply_ambient(&mut env, cli, ambient);
    let mut denied = exec_removed_keys(cli, &env, ambient);
    // A managed launch gets its token from its bootstrap, never from an older launch.
    if env
        .get("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
        .is_some_and(|bootstrap| !bootstrap.is_empty())
    {
        denied.push("GOBBY_AGENT_API_TOKEN".to_string());
    }
    let mut argv_prefix = vec!["/usr/bin/env".to_string()];
    for key in denied {
        env.remove(&key);
        argv_prefix.extend(["-u".to_string(), key]);
    }
    argv_prefix.push("--".to_string());
    for key in ["VIRTUAL_ENV", "VIRTUAL_ENV_PROMPT"] {
        env.insert(key.to_string(), String::new());
    }
    ProviderEnv { argv_prefix, env }
}

fn insert_identity(
    env: &mut BTreeMap<String, String>,
    payload: &SpawnPayload,
    front_door_url: &str,
    prompt_file: &Path,
) {
    let mut set = |key: &str, value: String| {
        env.insert(key.to_string(), value);
    };
    set("GOBBY_SESSION_ID", payload.session_id.clone());
    set("GOBBY_AGENT_RUN_ID", payload.run_id.clone());
    set("GOBBY_IS_SPAWNED_AGENT", "1".to_string());
    set("GOBBY_PROJECT_ID", payload.project_id.clone());
    set("GOBBY_AGENT_DEPTH", payload.agent_depth.to_string());
    set("GOBBY_MAX_AGENT_DEPTH", payload.max_agent_depth.to_string());
    set("GOBBY_DAEMON_URL", front_door_url.to_string());
    set("GOBBY_PROMPT_FILE", prompt_file.display().to_string());
    for (name, value) in [
        ("GOBBY_PARENT_SESSION_ID", &payload.parent_session_id),
        ("GOBBY_WORKFLOW_NAME", &payload.workflow_name),
    ] {
        if let Some(value) = non_empty(value) {
            env.insert(name.to_string(), value.to_string());
        } else {
            env.remove(name);
        }
    }
}

/// Applies `extra_env`: `PATH` merges with the managed tool bin, reserved keys are skipped,
/// and every other key overrides.
fn apply_extra_env(
    env: &mut BTreeMap<String, String>,
    payload: &SpawnPayload,
    gobby_home: &Path,
    ambient: &BTreeMap<String, String>,
) {
    for (key, value) in &payload.extra_env {
        if key == "PATH" {
            merge_spawn_path(env, value, gobby_home, ambient);
        } else if !RESERVED_EXTRA_ENV_KEYS.contains(&key.as_str()) {
            env.insert(key.clone(), value.clone());
        }
    }
}

/// The variables a provider reads its server's address and key from.
pub(super) fn endpoint_variables(provider: &str) -> Option<(&'static str, &'static str)> {
    Some(match provider {
        "claude" => ("ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN"),
        "codex" => ("OPENAI_BASE_URL", "OPENAI_API_KEY"),
        "grok" => ("GROK_API_BASE", "XAI_API_KEY"),
        "droid" => ("FACTORY_API_BASE_URL", "FACTORY_API_KEY"),
        _ => return None,
    })
}

/// Claude's managed env.
fn apply_claude_env(env: &mut BTreeMap<String, String>, cwd: &Path) {
    env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    env.insert(
        "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION".into(),
        "false".into(),
    );
    env.insert("MCP_TIMEOUT".into(), MCP_TIMEOUT_VALUE.into());
    if cwd.join(".mcp.json").exists() {
        env.insert(
            "MCP_CONNECT_TIMEOUT_MS".into(),
            MCP_CONNECT_TIMEOUT_MS_VALUE.into(),
        );
    }
}

/// What a provider reads a key or a sign-in from besides the variable of its server's key.
fn other_credentials(provider: &str) -> &'static [&'static str] {
    match provider {
        "claude" => &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        "codex" => &["CODEX_API_KEY"],
        "grok" => &["GROK_API_KEY"],
        _ => &[],
    }
}

/// The provider's endpoint pair. Each variable is set only when the payload supplies it, but a
/// server without a key gets a placeholder, so that the daemon's own key is not used there.
fn apply_endpoint(env: &mut BTreeMap<String, String>, payload: &SpawnPayload) {
    let Some((base_key, key_key)) = endpoint_variables(&payload.provider) else {
        return;
    };
    let mut token = non_empty(&payload.api_token);
    if let Some(base) = non_empty(&payload.api_base) {
        env.insert(base_key.into(), base.into());
        token = token.or(Some(NO_ENDPOINT_KEY));
    }
    if let Some(token) = token {
        env.insert(key_key.into(), token.into());
    }
}

/// The native env policy's ambient layer: allowlisted keys the spawn does not already set.
pub(super) fn apply_ambient(
    env: &mut BTreeMap<String, String>,
    cli: &str,
    ambient: &BTreeMap<String, String>,
) {
    for key in UNIVERSAL_ALLOWLIST.iter().chain(cli_allowlist(cli).iter()) {
        let Some(value) = ambient.get(*key) else {
            continue;
        };
        // Empty ambient values pass through only for the Claude secure-storage namespace.
        if value.is_empty() && *key != "CLAUDE_SECURESTORAGE_CONFIG_DIR" {
            continue;
        }
        env.entry((*key).to_string())
            .or_insert_with(|| value.clone());
    }
}

/// Port of `merge_spawn_path`: the preferred entries, then the base entries, deduplicated,
/// with the managed tool bin placed ahead of them.
fn merge_spawn_path(
    env: &mut BTreeMap<String, String>,
    preferred: &str,
    gobby_home: &Path,
    ambient: &BTreeMap<String, String>,
) {
    let base = env
        .get("PATH")
        .or_else(|| ambient.get("PATH"))
        .cloned()
        .unwrap_or_default();
    let managed_bin = gobby_home.join("bin").display().to_string();
    let mut entries: Vec<&str> = Vec::new();
    for entry in preferred.split(':').chain(base.split(':')) {
        if !entry.is_empty() && !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.retain(|entry| *entry != managed_bin);
    let insert_at = entries
        .iter()
        .take_while(|entry| is_isolated_gobby_bin(entry, &managed_bin))
        .count();
    entries.insert(insert_at, &managed_bin);
    env.insert("PATH".to_string(), entries.join(":"));
}

/// Another checkout's `~/.gobby/bin`, which stays ahead of the managed bin only when leading.
fn is_isolated_gobby_bin(entry: &str, managed_bin: &str) -> bool {
    if entry == managed_bin {
        return false;
    }
    let path = Path::new(entry);
    path.file_name().is_some_and(|name| name == "bin")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == ".gobby")
}

/// The variables of the daemon's environment that `cli` may get.
pub(crate) fn allowed_ambient(
    cli: &str,
    ambient: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    apply_ambient(&mut env, cli, ambient);
    env
}

fn cli_allowlist(cli: &str) -> &'static [&'static str] {
    match cli {
        "claude" => &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_MODEL",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
            "AZURE_OPENAI_API_KEY",
            "AZURE_OPENAI_ENDPOINT",
            "DISABLE_AUTOUPDATER",
        ],
        "codex" => &[
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_ORG_ID",
            "OPENAI_MODEL",
        ],
        "grok" => &["XAI_API_KEY", "GROK_API_KEY", "GROK_API_BASE"],
        "droid" => &[
            "FACTORY_API_KEY",
            "FACTORY_BASE_URL",
            "FACTORY_API_BASE_URL",
        ],
        _ => &[],
    }
}

/// Cargo keys every launch removes at exec, as Python's `REMOVED_CARGO_ENV_KEYS`. Agent
/// builds are plain incremental builds with no compiler wrapper. Cargo reads any set
/// `CARGO_INCREMENTAL`, blank included, as incremental off, and the native host hands its
/// child the daemon environment, so a blank override is not enough.
const REMOVED_CARGO_ENV_KEYS: &[&str] = &[
    "CARGO_INCREMENTAL",
    "RUSTC_WRAPPER",
    "SCCACHE_DIR",
    "SCCACHE_SERVER_UDS",
];

/// Key prefix every launch removes at exec, as Python's `REMOVED_CARGO_ENV_PREFIXES`. sccache
/// reads every `SCCACHE_*` setting, so the named list alone leaves some behind.
const REMOVED_CARGO_ENV_PREFIX: &str = "SCCACHE_";

/// Keys one launch removes at exec: the CLI's denied keys, the named Cargo keys, then each
/// prefixed key the launch env or the daemon's inherited env carries, sorted and de-duplicated.
fn exec_removed_keys(
    cli: &str,
    env: &BTreeMap<String, String>,
    ambient: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut denied: Vec<String> = denied_ambient_keys(cli)
        .iter()
        .chain(REMOVED_CARGO_ENV_KEYS)
        .map(|key| (*key).to_string())
        .collect();
    let prefixed: BTreeSet<String> = env
        .keys()
        .chain(ambient.keys())
        .filter(|key| key.starts_with(REMOVED_CARGO_ENV_PREFIX))
        .cloned()
        .collect();
    let extra: Vec<String> = prefixed
        .into_iter()
        .filter(|key| !denied.contains(key))
        .collect();
    denied.extend(extra);
    denied
}

/// Ambient keys a provider CLI must not inherit, sorted as Python's `denied_ambient_keys`.
fn denied_ambient_keys(cli: &str) -> &'static [&'static str] {
    match cli {
        "agy" => &[
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
        ],
        _ => &[],
    }
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|text| !text.is_empty())
}
