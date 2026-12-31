//! The variables that the compose file needs, from the bootstrap file, the hub and the assets.
//!
//! They win over the caller's environment for every name that Gobby owns. The passwords among
//! them leave this module only as a child's environment, and [`ComposeRuntime::mask`] removes
//! them from any text that comes back.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::Path;

use gobby_core::bootstrap::{
    DatastoreMode, parse_files_home_view, parse_hub_database_bootstrap,
    postgres_database_url_from_bootstrap,
};
use gobby_core::child::ProviderEnvironment;
use percent_encoding::percent_decode_str;
use reqwest::Url;
use serde_json::Value;

const QDRANT_URL: &str = "databases.qdrant.url";
const QDRANT_PORT: &str = "databases.qdrant.port";
const FALKOR_HOST: &str = "databases.falkordb.host";
const FALKOR_PORT: &str = "databases.falkordb.port";
const FALKOR_PASSWORD: &str = "databases.falkordb.password";
/// The stored settings that a compose run needs.
pub const SETTINGS: [&str; 5] = [
    QDRANT_URL,
    QDRANT_PORT,
    FALKOR_HOST,
    FALKOR_PORT,
    FALKOR_PASSWORD,
];

/// A compose profile, which is also the name of its one service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Postgres,
    Qdrant,
    FalkorDb,
}

impl Profile {
    pub const ALL: [Self; 3] = [Self::Postgres, Self::Qdrant, Self::FalkorDb];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Qdrant => "qdrant",
            Self::FalkorDb => "falkordb",
        }
    }
}

/// What the services need from the hub database. Errors are shown to the operator, so an
/// implementation gives fixed texts without an address or a value.
pub trait Hub: Sync {
    /// Brings the hub to this binary's schema. Without the daemon's singleton nothing is
    /// changed, which is an error only when `require_owner` is set.
    fn apply_schema(&self, require_owner: bool) -> impl Future<Output = Result<(), String>> + Send;

    /// The stored values of [`SETTINGS`]; a key without a row is absent.
    fn settings(&self) -> impl Future<Output = Result<BTreeMap<String, Value>, String>> + Send;

    /// One secret of the secret store, or nothing when no row has that name.
    fn secret(&self, name: &str) -> impl Future<Output = Result<Option<String>, String>> + Send;
}

/// The resolved variables of one compose run. It has no `Debug`, because it holds passwords.
pub struct ComposeRuntime {
    environment: ProviderEnvironment,
    profiles: Vec<Profile>,
    passwords: Vec<String>,
}

impl ComposeRuntime {
    pub fn environment(&self) -> &ProviderEnvironment {
        &self.environment
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    /// `text` without the passwords, in the forms in which the environment and the URL hold them.
    pub fn mask(&self, text: &str) -> String {
        self.passwords
            .iter()
            .fold(text.to_owned(), |text, password| {
                text.replace(password.as_str(), "[redacted]")
            })
    }

    fn set(&mut self, name: &str, value: impl Into<String>) -> Result<(), String> {
        let value = value.into();
        if value.is_empty() {
            return Err(format!("{name} must not be empty"));
        }
        self.environment.insert(name.into(), value.into());
        Ok(())
    }

    fn hide(&mut self, password: &str) {
        self.passwords.push(password.to_owned());
        // A longer form goes first, so that a shorter one cannot leave a part of it.
        self.passwords
            .sort_by_key(|password| std::cmp::Reverse(password.len()));
    }
}

/// The fields of `bootstrap.yaml` that the services need.
pub(super) struct Bootstrap {
    pub(super) datastore_mode: DatastoreMode,
    pub(super) files_home: Option<String>,
    bind_address: String,
    pub(super) database_url: Option<String>,
}

impl Bootstrap {
    pub(super) fn read(home: &Path) -> Result<Self, String> {
        let path = home.join("bootstrap.yaml");
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    datastore_mode: DatastoreMode::Local,
                    files_home: None,
                    bind_address: "127.0.0.1".into(),
                    database_url: None,
                });
            }
            Err(error) => return Err(format!("cannot stat bootstrap.yaml: {error}")),
        };
        require_private(&metadata)?;
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read bootstrap.yaml: {error}"))?;
        Self::parse(&text)
    }

    pub(super) fn parse(text: &str) -> Result<Self, String> {
        // The parser's message could quote the file, and the file holds a password.
        let document: serde_yaml::Value =
            serde_yaml::from_str(text).map_err(|_| "bootstrap.yaml is not valid YAML")?;
        let bind_address = match document.get("services_bind_address") {
            None => "127.0.0.1",
            Some(value) => value
                .as_str()
                .ok_or("services_bind_address must be a string")?,
        };
        // This parser's texts are fixed once the YAML is valid. The next one's can quote a key
        // or an address of the file.
        let view = parse_files_home_view(text).map_err(|error| error.to_string())?;
        let hub = parse_hub_database_bootstrap(text)
            .map_err(|_| "a database, daemon address or front_door field is invalid")?;
        Ok(Self {
            datastore_mode: view.datastore_mode,
            files_home: view
                .files_home
                .map(|path| path.to_string_lossy().into_owned()),
            bind_address: bind_address.to_owned(),
            database_url: hub.as_ref().and_then(postgres_database_url_from_bootstrap),
        })
    }

    /// The hub's host, for the line that says where a remote datastore is.
    pub(super) fn database_host(&self) -> String {
        self.database_url
            .as_deref()
            .and_then(|url| Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_owned))
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| "configured hub".into())
    }
}

#[cfg(unix)]
fn require_private(metadata: &fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let bits = metadata.permissions().mode() & 0o777;
    if bits == 0o600 {
        return Ok(());
    }
    Err(format!(
        "bootstrap.yaml permissions must be 0600 (owner read/write only): file has {bits:#04o}"
    ))
}

#[cfg(not(unix))]
fn require_private(_metadata: &fs::Metadata) -> Result<(), String> {
    Ok(())
}

/// The variables for `profiles`. The hub is asked only when they go beyond PostgreSQL.
pub async fn resolve(
    home: &Path,
    assets: &Path,
    hub: &impl Hub,
    profiles: &[Profile],
) -> Result<ComposeRuntime, String> {
    let mut runtime = resolve_postgres(home, assets)?;
    runtime.profiles = profiles.to_vec();
    let qdrant = profiles.contains(&Profile::Qdrant);
    let falkor = profiles.contains(&Profile::FalkorDb);
    if !qdrant && !falkor {
        return Ok(runtime);
    }
    let settings = hub
        .settings()
        .await
        .map_err(|error| format!("Could not read managed-service config_store values: {error}"))?;
    if qdrant {
        if text(&settings, QDRANT_URL).is_none() {
            return Err(format!(
                "Qdrant config is required; {QDRANT_URL} must be set by `gobby install`"
            ));
        }
        set_qdrant_ports(&mut runtime, port(&settings, QDRANT_PORT, 6333)?)?;
    }
    if falkor {
        let host = match settings.get(FALKOR_HOST) {
            None => "127.0.0.1",
            Some(_) => text(&settings, FALKOR_HOST)
                .ok_or_else(|| format!("{FALKOR_HOST} must be a non-empty string"))?,
        };
        let port = port(&settings, FALKOR_PORT, 16379)?;
        let name = settings
            .get(FALKOR_PASSWORD)
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix("$secret:"))
            .ok_or_else(|| format!("{FALKOR_PASSWORD} must be a SecretStore reference"))?;
        let missing = || {
            let name = if name.is_empty() { "<empty>" } else { name };
            format!("FalkorDB SecretStore entry '{name}' is missing")
        };
        if name.is_empty() {
            return Err(missing());
        }
        let password = hub.secret(name).await?.ok_or_else(missing)?;
        if password.is_empty() {
            return Err(format!("FalkorDB SecretStore entry '{name}' is empty"));
        }
        set_falkor(&mut runtime, host, port, &password)?;
    }
    Ok(runtime)
}

pub(super) fn set_falkor(
    runtime: &mut ComposeRuntime,
    host: &str,
    port: u16,
    password: &str,
) -> Result<(), String> {
    runtime.hide(password);
    runtime.set("GOBBY_FALKORDB_HOST", host)?;
    runtime.set("GOBBY_FALKORDB_PASSWORD", password)?;
    runtime.set("GOBBY_FALKORDB_PORT", port.to_string())
}

pub(super) fn resolve_qdrant_install(
    bootstrap: &Bootstrap,
    path: &Path,
    assets: &Path,
    port: u16,
) -> Result<ComposeRuntime, String> {
    let mut runtime = postgres_runtime(bootstrap, path, assets)?;
    runtime.profiles = vec![Profile::Qdrant];
    set_qdrant_ports(&mut runtime, port)?;
    Ok(runtime)
}

fn set_qdrant_ports(runtime: &mut ComposeRuntime, http: u16) -> Result<(), String> {
    let grpc = http
        .checked_add(1)
        .ok_or_else(|| "GOBBY_QDRANT_GRPC_PORT must be between 1 and 65535".to_owned())?;
    runtime.set("GOBBY_QDRANT_HTTP_PORT", http.to_string())?;
    runtime.set("GOBBY_QDRANT_GRPC_PORT", grpc.to_string())
}

/// The variables that every compose run needs, without the hub: compose fills in the whole file
/// whatever the profiles are.
pub fn resolve_postgres(home: &Path, assets: &Path) -> Result<ComposeRuntime, String> {
    let path = home.join("bootstrap.yaml");
    let bootstrap =
        Bootstrap::read(home).map_err(|error| format!("Invalid {}: {error}", path.display()))?;
    postgres_runtime(&bootstrap, &path, assets)
}

pub(super) fn postgres_runtime(
    bootstrap: &Bootstrap,
    path: &Path,
    assets: &Path,
) -> Result<ComposeRuntime, String> {
    if bootstrap.datastore_mode == DatastoreMode::Remote {
        return Err(
            "this machine is in datastore_mode: remote; compose management runs on the hub".into(),
        );
    }
    let files_home = bootstrap
        .files_home
        .as_deref()
        .ok_or("files_home is not configured")?;
    let database_url = bootstrap.database_url.as_deref().ok_or_else(|| {
        format!(
            "{} must define a PostgreSQL database_url for managed services",
            path.display()
        )
    })?;

    let mut runtime = ComposeRuntime {
        environment: ProviderEnvironment::new(),
        profiles: vec![Profile::Postgres],
        passwords: Vec::new(),
    };
    set_postgres(&mut runtime, database_url)?;
    set_pg_search(&mut runtime, assets)?;
    runtime.environment.insert(
        "GOBBY_SERVICES_BIND_ADDRESS".into(),
        bootstrap.bind_address.as_str().into(),
    );
    runtime.set("GOBBY_FILES_HOME", files_home)?;
    Ok(runtime)
}

fn set_postgres(runtime: &mut ComposeRuntime, database_url: &str) -> Result<(), String> {
    let url = Url::parse(database_url)
        .map_err(|_| "bootstrap.yaml database_url is not a valid PostgreSQL URL")?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err(
            "bootstrap.yaml database_url must use postgresql:// for managed services".into(),
        );
    }
    let encoded = url.password().unwrap_or_default();
    let user = decode(url.username());
    let password = decode(encoded);
    let database = decode(url.path().trim_start_matches('/'));
    let port = url.port().filter(|port| *port != 0);
    let missing: Vec<_> = [
        ("username", user.is_empty()),
        ("password", password.is_empty()),
        ("port", port.is_none()),
        ("database", database.is_empty()),
    ]
    .into_iter()
    .filter_map(|(name, missing)| missing.then_some(name))
    .collect();
    let (Some(port), true) = (port, missing.is_empty()) else {
        return Err(format!(
            "bootstrap.yaml database_url is missing PostgreSQL {}; \
             run `gobby postgres install` or repair the DSN",
            missing.join(", ")
        ));
    };
    runtime.hide(encoded);
    runtime.hide(&password);
    runtime.set("GOBBY_POSTGRES_DB", database)?;
    runtime.set("GOBBY_POSTGRES_USER", user)?;
    runtime.set("GOBBY_POSTGRES_PASSWORD", password)?;
    runtime.set("GOBBY_POSTGRES_PORT", port.to_string())
}

/// The pinned pg_search release for this machine's processor.
fn set_pg_search(runtime: &mut ComposeRuntime, assets: &Path) -> Result<(), String> {
    let invalid = |cause: &str| format!("Bundled pg_search version manifest is invalid: {cause}");
    let path = assets.join("postgres-pgsearch").join("version.json");
    let text = fs::read_to_string(path).map_err(|error| invalid(&error.to_string()))?;
    let manifest: Value =
        serde_json::from_str(&text).map_err(|error| invalid(&error.to_string()))?;
    let field = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    let version =
        field(&manifest["pg_search_version"]).ok_or_else(|| invalid("no pg_search_version"))?;
    let digest = field(&manifest["pg_search_sha256_by_arch"][architecture])
        .or_else(|| field(&manifest["pg_search_sha256"]))
        .ok_or_else(|| invalid("no pg_search_sha256"))?;
    runtime.set("GOBBY_PG_SEARCH_VERSION", version)?;
    runtime.set("GOBBY_PG_SEARCH_SHA256", digest)
}

fn text<'a>(settings: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    settings
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn port(settings: &BTreeMap<String, Value>, key: &str, default: u16) -> Result<u16, String> {
    let number = match settings.get(key) {
        None => return Ok(default),
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(_) => None,
    }
    .ok_or_else(|| format!("{key} must be a valid TCP port"))?;
    u16::try_from(number)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| format!("{key} must be between 1 and 65535"))
}

fn decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}
