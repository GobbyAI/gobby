//! Provider CLI discovery uses fixed operations and the existing clients.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use gobby_ai::host::TransportError;
use gobby_core::acp::codex::{CodexCallbacks, CodexClient, CodexLaunchOptions};
use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpLaunchOptions, ChildEnvironment, ClientError, SupervisorCommand,
};
use gobby_core::child::WATCHDOG_ARG;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const ENV: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "USER",
    "LOGNAME",
    "PATH",
    "SYSTEMROOT",
    "CODEX_HOME",
];

pub(super) fn environment() -> ChildEnvironment {
    ENV.iter()
        .filter_map(|key| std::env::var_os(key).map(|value| ((*key).into(), value)))
        .collect()
}

pub(super) async fn codex_models(
    executable: PathBuf,
    limit: usize,
    hidden: bool,
) -> Result<Vec<Value>, TransportError> {
    let client = CodexClient::connect(
        CodexLaunchOptions {
            command: executable,
            parent_env: environment(),
            ..CodexLaunchOptions::default()
        },
        CodexCallbacks::default(),
    )
    .await
    .map_err(|_| unavailable())?;
    let result = client.list_models(limit, hidden).await;
    let _ = client.stop().await;
    result.map_err(|_| unavailable())
}

pub(super) async fn grok_session(
    executable: PathBuf,
    home: PathBuf,
) -> Result<Value, TransportError> {
    let cwd = home.join("provider-model-discovery").join("grok");
    tokio::fs::create_dir_all(&cwd)
        .await
        .map_err(|_| unavailable())?;
    let supervisor = std::env::current_exe().map_err(|_| unavailable())?;
    let mut client = start_grok(AcpLaunchOptions {
        cli_name: "grok".into(),
        display_name: "Grok".into(),
        cli_path: Some(executable),
        base_args: ["agent", "--no-leader", "stdio"]
            .map(OsString::from)
            .to_vec(),
        extra_args: Vec::new(),
        base_env: environment(),
        env_overrides: ChildEnvironment::new(),
        required_env: ChildEnvironment::new(),
        cwd,
        roots: Vec::new(),
        additional_directories: Vec::new(),
        session_id: None,
        request_timeout: DISCOVERY_TIMEOUT,
        prompt_timeout: None,
        protocol_version: 1,
        auto_session: false,
        supports_cached_auth: true,
        model: None,
        reasoning_effort: None,
        purpose: "model-discovery".into(),
        sandbox: None,
        supervisor: SupervisorCommand {
            executable: supervisor,
            dispatch_arg: WATCHDOG_ARG.into(),
        },
    })
    .await
    .map_err(|_| unavailable())?;
    let result = client.create_session(None).await;
    client.stop().await;
    result.map_err(|_| unavailable())
}

fn start_grok(
    options: AcpLaunchOptions,
) -> impl Future<Output = Result<AcpClient, ClientError>> + Send {
    AcpClient::start(options, AcpCallbacks::default())
}

pub(super) async fn codex_cache() -> Result<BTreeMap<String, i32>, TransportError> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
        .ok_or_else(unavailable)?;
    let cache = read_cache(&home).await?;
    let models = cache["models"].as_array().ok_or_else(unavailable)?;
    Ok(models
        .iter()
        .filter_map(|model| {
            let name = model["slug"].as_str()?.trim();
            let size = i32::try_from(model["context_window"].as_i64()?).ok()?;
            (!name.is_empty() && size > 0).then(|| (name.to_owned(), size))
        })
        .collect())
}

pub(super) async fn grok_cache() -> Result<Vec<Value>, TransportError> {
    let home = dirs::home_dir().ok_or_else(unavailable)?.join(".grok");
    let cache = read_cache(&home).await?;
    let models = &cache["models"];
    let entries = models
        .as_array()
        .or_else(|| {
            models["availableModels"]
                .as_array()
                .filter(|entries| !entries.is_empty())
        })
        .or_else(|| models["models"].as_array())
        .ok_or_else(unavailable)?;
    Ok(entries
        .iter()
        .filter_map(|model| {
            let id = field(model, &["modelId", "id", "model"])?;
            let label = field(model, &["name", "label"]).unwrap_or(id);
            let meta = &model["_meta"];
            let window = meta["totalContextTokens"]
                .as_u64()
                .filter(|value| *value > 0)
                .or_else(|| meta["context_length"].as_u64().filter(|value| *value > 0));
            Some(json!({"value": id, "label": label, "context_length": window}))
        })
        .collect())
}

fn field<'a>(model: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        model[*key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

async fn read_cache(home: &Path) -> Result<Value, TransportError> {
    if !home.is_absolute() {
        return Err(unavailable());
    }
    let path = home.join("models_cache.json");
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|_| unavailable())?;
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES as u64 {
        return Err(unavailable());
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| unavailable())?;
    let mut data = Vec::new();
    file.take(MAX_CACHE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|_| unavailable())?;
    if data.len() > MAX_CACHE_BYTES {
        return Err(unavailable());
    }
    serde_json::from_slice(&data).map_err(|_| unavailable())
}

pub(super) fn unavailable() -> TransportError {
    TransportError::Other("Capability discovery unavailable".into())
}
