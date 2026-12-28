//! Read the hub and local installation state for operator commands.

mod datastores;
mod git_hooks;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::config::{FalkorConfig, secret_marker_prefix};
use gobby_core::dependencies::{DependencyState, DependencyStatus};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::schema_identity;
use gobby_runtime::secrets::SecretStore;
use postgres::config::Host;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use super::Caller;

const HUB_DEADLINE: Duration = Duration::from_secs(2);
const EMBEDDING_BASE: &str = "ai.embeddings.api_base";
const EMBEDDING_KEY: &str = "ai.embeddings.api_key";
const EMBEDDING_MODEL: &str = "ai.embeddings.model";
const EMBEDDING_DIM: &str = "ai.embeddings.dim";
const FALKOR_HOST: &str = "databases.falkordb.host";
const FALKOR_PORT: &str = "databases.falkordb.port";
const FALKOR_PASSWORD: &str = "databases.falkordb.password";
const CONFIG_KEYS: &[&str] = &[
    EMBEDDING_BASE,
    EMBEDDING_KEY,
    EMBEDDING_MODEL,
    EMBEDDING_DIM,
    FALKOR_HOST,
    FALKOR_PORT,
    FALKOR_PASSWORD,
    "databases.qdrant.url",
    "chat.candidates",
    "ui_exposure.mode",
    "ui_exposure.port",
    "mcp_exposure.mode",
    "mcp_exposure.port",
];

#[derive(Clone, Copy)]
enum Failure {
    HubUnavailable,
    Query,
    TimedOut,
    InvalidConfig,
    SecretUnavailable,
    FalkorUnavailable,
    LocalRead,
}

impl Failure {
    fn section(self) -> Value {
        let (class, message) = match self {
            Self::HubUnavailable => ("hub_unavailable", "PostgreSQL hub unavailable"),
            Self::Query => ("postgres_query_failed", "PostgreSQL status query failed"),
            Self::TimedOut => ("status_timed_out", "Status read timed out"),
            Self::InvalidConfig => ("invalid_config", "Stored configuration is invalid"),
            Self::SecretUnavailable => ("secret_unavailable", "Configured secret unavailable"),
            Self::FalkorUnavailable => ("falkor_unavailable", "FalkorDB unavailable"),
            Self::LocalRead => ("local_read_failed", "Local status read failed"),
        };
        json!({"error": {"class": class, "message": message}})
    }
}

#[derive(Serialize)]
struct Report {
    #[serde(flatten)]
    hub: HubReport,
    srt: DependencyStatus,
}

#[derive(Serialize)]
struct HubReport {
    schema: Value,
    git_hooks: Value,
    embedding_provider: Value,
    config_mismatches: Value,
    postgres: Value,
    qdrant: Value,
    falkordb: Value,
    exposures: Value,
}

impl HubReport {
    fn failed(failure: Failure) -> Self {
        Self {
            schema: failure.section(),
            git_hooks: failure.section(),
            embedding_provider: failure.section(),
            config_mismatches: failure.section(),
            postgres: failure.section(),
            qdrant: failure.section(),
            falkordb: failure.section(),
            exposures: failure.section(),
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, _caller: Caller) -> i32 {
    let report = match (
        gobby_core::gobby_home(),
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
    ) {
        (Ok(home), Ok(runtime)) => runtime.block_on(async {
            let srt_home = home.clone();
            let (hub, srt) = tokio::join!(
                read_hub(&home),
                tokio::task::spawn_blocking(move || read_srt(&srt_home)),
            );
            Report {
                hub,
                srt: srt.unwrap_or_else(|_| srt_unavailable()),
            }
        }),
        _ => Report {
            hub: HubReport::failed(Failure::LocalRead),
            srt: srt_unavailable(),
        },
    };
    let mut stdout = io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &report).is_err()
        || stdout
            .write_all(b"\n")
            .and_then(|()| stdout.flush())
            .is_err()
    {
        return 1;
    }
    0
}

fn srt_unavailable() -> DependencyStatus {
    DependencyStatus {
        state: DependencyState::Unavailable,
        error: Some("SRT is unavailable on this platform".into()),
        ..DependencyStatus::default()
    }
}

fn read_srt(home: &Path) -> DependencyStatus {
    #[cfg(unix)]
    return crate::nodes::agents::sandbox::read_srt_status(home);
    #[cfg(not(unix))]
    {
        let _ = home;
        srt_unavailable()
    }
}

async fn read_hub(home: &Path) -> HubReport {
    let url = std::env::var("GOBBY_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let url = match url {
        Some(url) => url,
        None => match gobby_core::bootstrap::postgres_database_url_from_bootstrap_file(
            &home.join("bootstrap.yaml"),
        ) {
            Ok(Some(url)) => url,
            Ok(None) => return HubReport::failed(Failure::HubUnavailable),
            Err(_) => return HubReport::failed(Failure::InvalidConfig),
        },
    };
    let Ok(config) = url.parse::<postgres::Config>() else {
        return HubReport::failed(Failure::InvalidConfig);
    };
    let Ok(pool) = Pool::build(
        &url,
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-status-read".into(),
            acquire_timeout: HUB_DEADLINE,
        },
    ) else {
        return HubReport::failed(Failure::InvalidConfig);
    };
    let pool = Arc::new(pool);
    let database = read(pool.read_snapshot(async |tx| {
        let row = tx.query_one("SELECT current_database()", &[]).await?;
        Ok(row.try_get::<_, String>(0)?)
    }))
    .await;
    let database = match database {
        Ok(database) => database,
        Err(Failure::TimedOut) => return HubReport::failed(Failure::HubUnavailable),
        Err(failure) => return HubReport::failed(failure),
    };
    let host = config.get_hosts().first().map(|host| match host {
        Host::Tcp(host) => host.clone(),
        #[cfg(unix)]
        Host::Unix(path) => path.to_string_lossy().into_owned(),
    });
    let postgres = json!({"host": host, "database": database});
    let (schema, git_hooks, settings) = tokio::join!(
        read_schema(&pool),
        read_git_hooks(&pool, home),
        read_config(&pool),
    );
    let mut report = HubReport {
        schema,
        git_hooks,
        postgres,
        ..HubReport::failed(Failure::Query)
    };
    let settings = match settings {
        Ok(settings) => settings,
        Err(failure) => {
            report.embedding_provider = failure.section();
            report.config_mismatches = failure.section();
            report.qdrant = failure.section();
            report.falkordb = failure.section();
            report.exposures = failure.section();
            return report;
        }
    };
    let secrets = SecretStore::new(pool, home.to_path_buf());
    (report.embedding_provider, report.qdrant, report.falkordb) = tokio::join!(
        read_embedding(&settings, &secrets),
        async { json!(datastores::qdrant(home, settings.get("databases.qdrant.url")).await) },
        read_falkor(&settings, &secrets),
    );
    report.config_mismatches = config_mismatches(&settings);
    report.exposures = exposures(&settings).unwrap_or_else(Failure::section);
    report
}

async fn read<T>(query: impl Future<Output = Result<T, TransactionError>>) -> Result<T, Failure> {
    match timeout(HUB_DEADLINE, query).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(TransactionError::Pool(_))) => Err(Failure::HubUnavailable),
        Ok(Err(_)) => Err(Failure::Query),
        Err(_) => Err(Failure::TimedOut),
    }
}

async fn read_schema(pool: &Pool) -> Value {
    let head = read(pool.read_snapshot(async |tx| {
        let exists = tx
            .query_one(
                "SELECT to_regclass('public.schema_migrations') IS NOT NULL",
                &[],
            )
            .await?;
        if !exists.try_get::<_, bool>(0)? {
            return Ok(0);
        }
        let head = tx
            .query_one(
                "SELECT COALESCE(MAX(version), 0) FROM public.schema_migrations",
                &[],
            )
            .await?;
        Ok(head.try_get::<_, i32>(0)?)
    }))
    .await;
    match head {
        Ok(head) => {
            json!({"database_head": head, "expected_head": schema_identity().latest_asset.version})
        }
        Err(failure) => failure.section(),
    }
}

async fn read_git_hooks(pool: &Pool, home: &Path) -> Value {
    let machine = read_machine_id_from_home(home)
        .ok()
        .and_then(|id| Uuid::parse_str(&id).ok());
    let Some(machine) = machine else {
        return json!({});
    };
    let roots = read(pool.read_snapshot(async |tx| {
        let rows = tx
            .query(
                "SELECT root_path FROM project_checkouts WHERE machine_id = $1",
                &[&machine],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<String>, _>>()?)
    }))
    .await;
    let roots = match roots {
        Ok(roots) => roots,
        Err(failure) => return failure.section(),
    };
    match tokio::task::spawn_blocking(move || git_hooks::drift(roots)).await {
        Ok(Ok(drift)) => json!(drift),
        _ => Failure::LocalRead.section(),
    }
}

struct Settings(BTreeMap<String, Value>);

impl Settings {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn number(&self, key: &str) -> Option<i64> {
        self.0
            .get(key)?
            .as_i64()
            .or_else(|| self.get(key)?.parse().ok())
    }

    fn port(&self, key: &str) -> Option<u16> {
        u16::try_from(self.number(key)?)
            .ok()
            .filter(|port| *port != 0)
    }

    async fn secret(&self, key: &str, secrets: &SecretStore) -> Result<Option<String>, Failure> {
        let prefix = secret_marker_prefix();
        let Some(name) = self.get(key).and_then(|value| value.strip_prefix(&prefix)) else {
            return Ok(None);
        };
        match timeout(HUB_DEADLINE, secrets.secret(name)).await {
            Ok(Ok(secret)) => Ok(secret),
            Ok(Err(_)) => Err(Failure::SecretUnavailable),
            Err(_) => Err(Failure::TimedOut),
        }
    }
}

async fn read_config(pool: &Pool) -> Result<Settings, Failure> {
    read(pool.read_snapshot(async |tx| {
        let rows = tx
            .query(
                "SELECT key, value FROM config_store WHERE key = ANY($1)",
                &[&CONFIG_KEYS],
            )
            .await?;
        let mut settings = BTreeMap::new();
        for row in rows {
            let key: String = row.try_get(0)?;
            let value: String = row.try_get(1)?;
            let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
            settings.insert(key, value);
        }
        Ok(Settings(settings))
    }))
    .await
}

async fn read_embedding(settings: &Settings, secrets: &SecretStore) -> Value {
    if settings.number(EMBEDDING_DIM) == Some(0) {
        return json!({"provider": "none"});
    }
    let key = match settings.secret(EMBEDDING_KEY, secrets).await {
        Ok(key) => key,
        Err(failure) => return failure.section(),
    };
    let provider = datastores::embedding_provider(
        settings.get(EMBEDDING_MODEL),
        settings.get(EMBEDDING_BASE),
        key.as_deref(),
    )
    .await;
    json!({"provider": provider})
}

async fn read_falkor(settings: &Settings, secrets: &SecretStore) -> Value {
    let endpoint = settings.get(FALKOR_HOST).zip(settings.port(FALKOR_PORT));
    let has_secret = settings
        .get(FALKOR_PASSWORD)
        .is_some_and(|value| value.starts_with(&secret_marker_prefix()));
    let config = match (endpoint, has_secret) {
        (Some((host, port)), true) => match settings.secret(FALKOR_PASSWORD, secrets).await {
            Ok(Some(password)) => Some(FalkorConfig {
                host: host.into(),
                port,
                password: Some(password),
            }),
            Ok(None) => return Failure::SecretUnavailable.section(),
            Err(failure) => return failure.section(),
        },
        _ => None,
    };
    match datastores::falkor(config).await {
        Ok(status) => json!(status),
        Err(failure) => failure.section(),
    }
}

fn config_mismatches(settings: &Settings) -> Value {
    use gobby_core::child::{LookupMode, resolve_executable};

    let path = std::env::var_os("PATH");
    let found = |name| {
        resolve_executable(
            OsStr::new(name),
            Path::new("."),
            path.as_deref(),
            LookupMode::AbsolutePathOnly,
        )
        .is_some()
    };
    let mut issues = Vec::new();
    let claude_configured = settings
        .0
        .get("chat.candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| {
            candidates
                .iter()
                .filter_map(Value::as_str)
                .any(|candidate| candidate.split('/').next() == Some("claude"))
        });
    if claude_configured && !found("claude") {
        issues.push(json!({"subsystem": "Claude Code", "error": "chat candidates include Claude but claude CLI not in PATH"}));
    }
    if let Some(base) = settings.get(EMBEDDING_BASE) {
        for (port, name, executable) in [
            (":1234", "LM Studio", "lms"),
            (":11434", "Ollama", "ollama"),
        ] {
            if base.contains(port) && !found(executable) {
                issues.push(json!({"subsystem": name, "error": format!("embeddings configured for {name} but {executable} CLI not installed")}));
            }
        }
    }
    json!(issues)
}

fn exposures(settings: &Settings) -> Result<Value, Failure> {
    let exposure = |prefix: &str, modes: &[&str]| -> Result<Option<(&str, u16)>, Failure> {
        let mode_key = format!("{prefix}.mode");
        let port_key = format!("{prefix}.port");
        if !settings.0.contains_key(&mode_key) && !settings.0.contains_key(&port_key) {
            return Ok(None);
        }
        let mode = if settings.0.contains_key(&mode_key) {
            settings
                .get(&mode_key)
                .filter(|mode| modes.contains(mode))
                .ok_or(Failure::InvalidConfig)?
        } else {
            "off"
        };
        let port = if settings.0.contains_key(&port_key) {
            settings.port(&port_key).ok_or(Failure::InvalidConfig)?
        } else {
            443
        };
        Ok(Some((mode, port)))
    };
    let ui = exposure("ui_exposure", &["off", "tailnet"])?;
    let mcp = exposure("mcp_exposure", &["off", "tailnet", "funnel"])?;
    if let Some(("funnel", port)) = mcp
        && (![443, 8443, 10000].contains(&port) || ui == Some(("tailnet", port)))
    {
        return Err(Failure::InvalidConfig);
    }
    let row =
        |entry: Option<(&str, u16)>| entry.map(|(mode, port)| json!({"mode": mode, "port": port}));
    Ok(json!({"ui": row(ui), "mcp": row(mcp)}))
}
