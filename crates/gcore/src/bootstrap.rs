//! Bootstrap config resolution.
//!
//! Reads `~/.gobby/bootstrap.yaml` to discover how the Gobby daemon is
//! reachable: either an explicit dial URL or its TCP port and bind host.
//! Falls back to loopback defaults when the file is missing, unreadable, or
//! malformed — clients should always get *something* usable rather than error
//! on startup.
//!
//! The daemon advertises `bind_host` as a listen address. `0.0.0.0` and
//! `::` are valid listen addresses but invalid dial addresses — a user who
//! sets `bind_host: 0.0.0.0` to expose the daemon on their LAN must still
//! connect to `127.0.0.1` locally. Normalization lives in [`daemon_url`]
//! (the caller concerned with dialing), not here. This module returns a
//! loopback host as it was classified, with whitespace and either bracket
//! stripped, and any other host as written.
//!
//! [`daemon_url`]: crate::daemon_url

use std::path::{Path, PathBuf};

mod front_door;
mod lease_heartbeat;
pub(crate) mod run_mode;

pub use front_door::{
    DEFAULT_FRONT_DOOR_CERT, DEFAULT_FRONT_DOOR_KEY, FrontDoorBootstrap, RouteBackend,
    TlsBootstrap, TlsMode, is_loopback_address, is_loopback_host,
};
use front_door::{parse_front_door, stored_bind_host};
pub use lease_heartbeat::DEFAULT_LEASE_HEARTBEAT_TIMEOUT;
use run_mode::parse_hub_origin;

/// Default daemon port when bootstrap.yaml is missing or malformed.
pub const DEFAULT_DAEMON_PORT: u16 = 60887;

/// Default websocket port when bootstrap.yaml is missing or malformed.
pub const DEFAULT_WEBSOCKET_PORT: u16 = 60888;

/// Default bind host when bootstrap.yaml is missing or malformed.
pub const DEFAULT_BIND_HOST: &str = "127.0.0.1";

/// Default dev UI (Vite) port when bootstrap.yaml does not set `ui_port`.
pub const DEFAULT_UI_PORT: u16 = 60889;

/// Offset from a public port to the loopback port Python binds behind the front door.
pub const BACKEND_PORT_OFFSET: u16 = 100;

const BOOTSTRAP_FILENAME: &str = "bootstrap.yaml";

#[derive(Clone, PartialEq, Eq)]
pub struct HubDatabaseBootstrap {
    pub mode: RunMode,
    pub hub_daemon_url: Option<String>,
    pub hub_cert: Option<String>,
    pub database_url: Option<String>,
    pub api_key: Option<String>,
    pub daemon_url: Option<String>,
    pub bind_host: String,
    pub daemon_port: u16,
    pub websocket_port: u16,
    pub ui_port: u16,
    /// Answer deadline for a supervised daemon lease heartbeat.
    pub lease_heartbeat_timeout: std::time::Duration,
    pub front_door: FrontDoorBootstrap,
}

/// The native lifecycle and node relay share this bootstrap-derived mode.
/// A remote datastore always selects node mode, matching Python's BootstrapConfig.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    Standalone,
    Hub,
    Node,
}

impl std::fmt::Debug for HubDatabaseBootstrap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HubDatabaseBootstrap")
            .field("mode", &self.mode)
            .field("hub_daemon_url", &self.hub_daemon_url)
            .field("hub_cert", &self.hub_cert)
            .field("database_url", &self.database_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("daemon_url", &self.daemon_url)
            .field("bind_host", &self.bind_host)
            .field("daemon_port", &self.daemon_port)
            .field("websocket_port", &self.websocket_port)
            .field("ui_port", &self.ui_port)
            .field("front_door", &self.front_door)
            .finish()
    }
}

/// The front door's configured listening port, available in a family context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonPort(pub u16);

/// Return the loopback `(http, ws)` ports Python binds behind the front door.
pub fn backend_ports(daemon_port: u16, websocket_port: u16) -> anyhow::Result<(u16, u16)> {
    match (
        daemon_port.checked_add(BACKEND_PORT_OFFSET),
        websocket_port.checked_add(BACKEND_PORT_OFFSET),
    ) {
        (Some(http), Some(ws)) => Ok((http, ws)),
        _ => anyhow::bail!(
            "backend ports for {daemon_port}/{websocket_port} exceed 65535; \
             daemon_port and websocket_port must leave room for +{BACKEND_PORT_OFFSET}"
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatastoreMode {
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesHomeView {
    pub datastore_mode: DatastoreMode,
    pub files_home: Option<PathBuf>,
    pub hub_daemon_url: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum FilesHomeError {
    #[error("{0}")]
    Invalid(String),
}

/// A daemon endpoint as advertised by bootstrap.yaml.
///
/// `host` is the config's `bind_host` (or [`DEFAULT_BIND_HOST`]) as
/// [`HubDatabaseBootstrap`] stores it, a loopback host as it was classified;
/// callers that dial should apply [`crate::daemon_url`] to normalize
/// unroutable listen addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonEndpoint {
    pub daemon_url: Option<String>,
    pub host: String,
    pub port: u16,
}

impl Default for DaemonEndpoint {
    fn default() -> Self {
        Self {
            daemon_url: None,
            host: DEFAULT_BIND_HOST.to_string(),
            port: DEFAULT_DAEMON_PORT,
        }
    }
}

/// Resolve the path to `bootstrap.yaml` inside the Gobby home directory.
///
/// Respects `GOBBY_HOME` via [`crate::gobby_home`], falling back to
/// `~/.gobby`. Returns `None` when neither `GOBBY_HOME` nor the home
/// directory can be determined.
pub fn bootstrap_path() -> Option<PathBuf> {
    crate::gobby_home().ok().map(|h| h.join(BOOTSTRAP_FILENAME))
}

/// Read the daemon endpoint from the default bootstrap path.
///
/// Uses defaults for missing/unreadable files, malformed YAML, missing fields,
/// or no home directory. A wrong-typed `daemon_url` is a configuration error;
/// null and blank values are absent.
pub fn read_daemon_endpoint() -> anyhow::Result<DaemonEndpoint> {
    match bootstrap_path() {
        Some(path) => read_daemon_endpoint_at(&path),
        None => Ok(DaemonEndpoint::default()),
    }
}

/// Read the daemon endpoint from a specific bootstrap file path.
///
/// Exposed for tests and for callers that know the path explicitly.
/// Same fallback semantics as [`read_daemon_endpoint`].
pub fn read_daemon_endpoint_at(path: &Path) -> anyhow::Result<DaemonEndpoint> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Ok(DaemonEndpoint::default());
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&contents) else {
        return Ok(DaemonEndpoint::default());
    };

    let port = yaml
        .get("daemon_port")
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(DEFAULT_DAEMON_PORT);

    let host = yaml
        .get("bind_host")
        .and_then(|v| v.as_str())
        .map(stored_bind_host)
        .unwrap_or_else(|| DEFAULT_BIND_HOST.to_string());

    let daemon_url = match yaml.get("daemon_url") {
        None | Some(serde_yaml::Value::Null) => None,
        Some(serde_yaml::Value::String(value)) => non_empty_trimmed(value),
        Some(_) => anyhow::bail!("daemon_url must be a string"),
    };

    Ok(DaemonEndpoint {
        daemon_url,
        host,
        port,
    })
}

pub fn read_hub_database_bootstrap_file(
    path: &Path,
) -> anyhow::Result<Option<HubDatabaseBootstrap>> {
    if !path.exists() {
        return Ok(None);
    }

    let contents = std::fs::read_to_string(path).map_err(|error| {
        anyhow::anyhow!(
            "failed to read Gobby bootstrap at {}: {error}",
            path.display()
        )
    })?;
    parse_hub_database_bootstrap(&contents)
        .map_err(|error| anyhow::anyhow!("failed to parse {}: {error}", path.display()))
}

pub fn parse_hub_database_bootstrap(
    contents: &str,
) -> anyhow::Result<Option<HubDatabaseBootstrap>> {
    if contents.trim().is_empty() {
        return Ok(None);
    }
    let yaml: serde_yaml::Value = serde_yaml::from_str(contents)?;
    if yaml.is_null() {
        return Ok(None);
    }
    let Some(map) = yaml.as_mapping() else {
        anyhow::bail!("bootstrap.yaml must be a mapping");
    };

    // The front-door block's defaults and refusals depend on the bind host,
    // so it is read first and applies whether `front_door` is present or not.
    let bind_host = yaml
        .get("bind_host")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| DEFAULT_BIND_HOST.to_string());
    let front_door = parse_front_door(map.get("front_door"), &bind_host)?;
    let daemon_port = port_field(&yaml, "daemon_port", DEFAULT_DAEMON_PORT);
    let daemon_url = optional_string_field(map, "daemon_url")?;
    let (mode, hub_daemon_url) =
        run_mode::parse_mode_fields(map, &bind_host, daemon_port, daemon_url.as_deref())?;
    Ok(Some(HubDatabaseBootstrap {
        mode,
        hub_daemon_url,
        hub_cert: match map.get("hub_cert") {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => {
                let text = value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("hub_cert must be a string"))?;
                (!run_mode::python_strip(text).is_empty()).then(|| text.to_owned())
            }
        },
        database_url: optional_string_field(map, "database_url")?,
        api_key: optional_string_field(map, "api_key")?,
        daemon_url,
        bind_host: stored_bind_host(&bind_host),
        daemon_port,
        websocket_port: port_field(&yaml, "websocket_port", DEFAULT_WEBSOCKET_PORT),
        ui_port: port_field(&yaml, "ui_port", DEFAULT_UI_PORT),
        lease_heartbeat_timeout: lease_heartbeat::parse_timeout(map)?,
        front_door,
    }))
}

fn port_field(yaml: &serde_yaml::Value, name: &str, default: u16) -> u16 {
    yaml.get(name)
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(default)
}

pub fn postgres_database_url_from_bootstrap_file(path: &Path) -> anyhow::Result<Option<String>> {
    let Some(bootstrap) = read_hub_database_bootstrap_file(path)? else {
        return Ok(None);
    };
    Ok(postgres_database_url_from_bootstrap(&bootstrap))
}

pub fn postgres_database_url_from_bootstrap(bootstrap: &HubDatabaseBootstrap) -> Option<String> {
    bootstrap.database_url.clone()
}

/// Read the typed files-home view from the default bootstrap path.
///
/// A missing file is owner-less local defaults. A present file is fail-closed.
pub fn read_files_home_view() -> Result<FilesHomeView, FilesHomeError> {
    match bootstrap_path() {
        Some(path) => read_files_home_view_at(&path),
        None => Ok(FilesHomeView {
            datastore_mode: DatastoreMode::Local,
            files_home: None,
            hub_daemon_url: None,
        }),
    }
}

/// Read the typed files-home view from a bootstrap file.
///
/// A missing file is owner-less local defaults. A present file is fail-closed.
pub fn read_files_home_view_at(path: &Path) -> Result<FilesHomeView, FilesHomeError> {
    if !path.exists() {
        return Ok(FilesHomeView {
            datastore_mode: DatastoreMode::Local,
            files_home: None,
            hub_daemon_url: None,
        });
    }
    let contents = std::fs::read_to_string(path).map_err(|error| {
        FilesHomeError::Invalid(format!("failed to read bootstrap.yaml: {error}"))
    })?;
    parse_files_home_view(&contents)
}

pub fn parse_files_home_view(contents: &str) -> Result<FilesHomeView, FilesHomeError> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(contents).map_err(|error| {
        FilesHomeError::Invalid(format!("bootstrap.yaml is not valid YAML: {error}"))
    })?;
    let Some(map) = yaml.as_mapping() else {
        return Err(FilesHomeError::Invalid(
            "bootstrap.yaml must contain a YAML mapping".to_string(),
        ));
    };
    let datastore_mode = match map.get("datastore_mode") {
        None => DatastoreMode::Local,
        Some(value) if value.as_str() == Some("local") => DatastoreMode::Local,
        Some(value) if value.as_str() == Some("remote") => DatastoreMode::Remote,
        _ => {
            return Err(FilesHomeError::Invalid(
                "datastore_mode must be one of: local, remote".to_owned(),
            ));
        }
    };
    let hub =
        run_mode::hub_flag(map).map_err(|error| FilesHomeError::Invalid(error.to_string()))?;
    if datastore_mode == DatastoreMode::Remote && hub {
        return Err(FilesHomeError::Invalid(
            "hub: true requires datastore_mode: local".to_owned(),
        ));
    }
    match datastore_mode {
        DatastoreMode::Local => {
            if run_mode::configured_value(map, "hub_daemon_url") {
                return Err(FilesHomeError::Invalid(
                    run_mode::LOCAL_HUB_URL_REFUSAL.to_owned(),
                ));
            }
            if !run_mode::configured_value(map, "files_home") {
                return Err(FilesHomeError::Invalid(
                    "files_home is required for datastore_mode: local".to_string(),
                ));
            }
            let raw = map["files_home"]
                .as_str()
                .ok_or_else(|| FilesHomeError::Invalid("files_home must be a string".to_owned()))?;
            Ok(FilesHomeView {
                datastore_mode,
                files_home: Some(parse_absolute_files_home(run_mode::python_strip(raw))?),
                hub_daemon_url: None,
            })
        }
        DatastoreMode::Remote => {
            if run_mode::configured_value(map, "files_home") {
                return Err(FilesHomeError::Invalid(
                    "files_home is not allowed on a remote bootstrap".to_string(),
                ));
            }
            let Some(raw) = run_mode::hub_daemon_url(map)
                .map_err(|error| FilesHomeError::Invalid(error.to_string()))?
            else {
                return Err(FilesHomeError::Invalid(
                    "hub_daemon_url is required for datastore_mode: remote".to_string(),
                ));
            };
            Ok(FilesHomeView {
                datastore_mode,
                files_home: None,
                hub_daemon_url: Some(parse_hub_origin(&raw)?),
            })
        }
    }
}

fn parse_absolute_files_home(value: &str) -> Result<PathBuf, FilesHomeError> {
    if value.starts_with('~') || !value.starts_with('/') {
        return Err(FilesHomeError::Invalid(
            "files_home must be an absolute path without ~".to_string(),
        ));
    }
    let path = PathBuf::from(value);
    if path.parent() == Some(Path::new("")) || path.parent() == Some(&path) {
        return Err(FilesHomeError::Invalid(
            "files_home must not be a filesystem root".to_string(),
        ));
    }
    Ok(path)
}

fn optional_string_field(map: &serde_yaml::Mapping, name: &str) -> anyhow::Result<Option<String>> {
    let key = serde_yaml::Value::String(name.to_string());
    match map.get(&key) {
        Some(serde_yaml::Value::Null) | None => Ok(None),
        Some(value) => match value.as_str() {
            Some(text) => Ok(non_empty_trimmed(text)),
            None => anyhow::bail!("bootstrap.yaml field `{name}` must be a string"),
        },
    }
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = run_mode::python_strip(value);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod ui_port_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn bootstrap_api_key_is_parsed() {
        let bootstrap = super::parse_hub_database_bootstrap("api_key: fixture-secret\n")
            .expect("bootstrap")
            .expect("mapping");
        assert_eq!(bootstrap.api_key.as_deref(), Some("fixture-secret"));
    }

    #[test]
    fn bootstrap_api_key_is_redacted() {
        let mut bootstrap = super::parse_hub_database_bootstrap("bind_host: 127.0.0.1\n")
            .expect("bootstrap")
            .expect("mapping");
        bootstrap.api_key = Some("fixture-secret".into());
        let debug = format!("{bootstrap:?}");
        assert!(debug.contains("api_key"));
        assert!(!debug.contains("fixture-secret"));
    }
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn missing_file_returns_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.yaml");
        assert_eq!(
            read_daemon_endpoint_at(&path).unwrap(),
            DaemonEndpoint::default()
        );
    }

    #[test]
    fn malformed_yaml_returns_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, ": : not valid yaml ::\n\t").unwrap();
        assert_eq!(
            read_daemon_endpoint_at(&path).unwrap(),
            DaemonEndpoint::default()
        );
    }

    #[test]
    fn empty_file_returns_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "").unwrap();
        assert_eq!(
            read_daemon_endpoint_at(&path).unwrap(),
            DaemonEndpoint::default()
        );
    }

    #[test]
    fn missing_fields_return_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "other_field: value\n").unwrap();
        assert_eq!(
            read_daemon_endpoint_at(&path).unwrap(),
            DaemonEndpoint::default()
        );
        assert_eq!(read_daemon_endpoint_at(&path).unwrap().host, "127.0.0.1");
    }

    #[test]
    fn reads_custom_port() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "daemon_port: 61234\n").unwrap();
        let ep = read_daemon_endpoint_at(&path).unwrap();
        assert_eq!(ep.port, 61234);
        assert_eq!(ep.host, DEFAULT_BIND_HOST);
    }

    #[test]
    fn reads_bootstrap_with_datastore_mode() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(
            &path,
            "datastore_mode: remote\ndaemon_port: 61234\nbind_host: 127.0.0.1\n",
        )
        .unwrap();

        let ep = read_daemon_endpoint_at(&path).unwrap();

        assert_eq!(ep.port, 61234);
        assert_eq!(ep.host, "127.0.0.1");
    }

    #[test]
    fn reads_custom_host_and_port() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "daemon_port: 60887\nbind_host: 0.0.0.0\n").unwrap();
        let ep = read_daemon_endpoint_at(&path).unwrap();
        assert_eq!(ep.port, 60887);
        assert_eq!(ep.host, "0.0.0.0");
    }

    #[test]
    fn reads_explicit_daemon_url() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(
            &path,
            "daemon_url: '  http://gobby.example.test:62000/  '\n\
             daemon_port: 60887\n\
             bind_host: 0.0.0.0\n",
        )
        .unwrap();
        let ep = read_daemon_endpoint_at(&path).unwrap();
        assert_eq!(
            ep.daemon_url.as_deref(),
            Some("http://gobby.example.test:62000/")
        );
        assert_eq!(ep.port, 60887);
        assert_eq!(ep.host, "0.0.0.0");
    }

    #[test]
    fn out_of_range_port_falls_back() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "daemon_port: 70000\n").unwrap();
        assert_eq!(
            read_daemon_endpoint_at(&path).unwrap().port,
            DEFAULT_DAEMON_PORT
        );
    }

    #[test]
    fn bootstrap_path_respects_gobby_home() {
        let _lock = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("GOBBY_HOME");
        let dir = tempdir().unwrap();
        // SAFETY: GOBBY_HOME mutation is serialized through TEST_ENV_LOCK and
        // restored before the lock is released.
        unsafe { std::env::set_var("GOBBY_HOME", dir.path()) };
        let path = bootstrap_path();
        // SAFETY: still holding TEST_ENV_LOCK; restores the original value.
        unsafe {
            match &previous {
                Some(value) => std::env::set_var("GOBBY_HOME", value),
                None => std::env::remove_var("GOBBY_HOME"),
            }
        }
        assert_eq!(path, Some(dir.path().join("bootstrap.yaml")));
    }

    #[test]
    fn postgres_database_url_missing_file_returns_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.yaml");

        assert_eq!(
            postgres_database_url_from_bootstrap_file(&path).unwrap(),
            None
        );
    }

    #[test]
    fn postgres_database_url_empty_file_returns_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "").unwrap();

        assert_eq!(
            postgres_database_url_from_bootstrap_file(&path).unwrap(),
            None
        );
    }

    #[test]
    fn postgres_database_url_null_file_returns_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "null\n").unwrap();

        assert_eq!(
            postgres_database_url_from_bootstrap_file(&path).unwrap(),
            None
        );
    }

    #[test]
    fn postgres_database_url_reads_postgres_url() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "database_url: postgresql://localhost/gobby\n").unwrap();

        assert_eq!(
            postgres_database_url_from_bootstrap_file(&path)
                .unwrap()
                .as_deref(),
            Some("postgresql://localhost/gobby")
        );
    }

    #[test]
    fn postgres_database_url_trims_url() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "database_url: '  postgresql://localhost/gobby  '\n").unwrap();

        assert_eq!(
            postgres_database_url_from_bootstrap_file(&path)
                .unwrap()
                .as_deref(),
            Some("postgresql://localhost/gobby")
        );
    }

    #[test]
    fn hub_database_bootstrap_reads_daemon_url() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(
            &path,
            "database_url: postgresql://localhost/gobby\n\
             daemon_url: '  http://gobby.example.test:62000/  '\n",
        )
        .unwrap();

        let bootstrap = read_hub_database_bootstrap_file(&path).unwrap().unwrap();

        assert_eq!(
            bootstrap.daemon_url.as_deref(),
            Some("http://gobby.example.test:62000/")
        );
    }

    #[test]
    fn postgres_database_url_ignores_legacy_backend_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(
            &path,
            "hub_backend: local-file\ndatabase_url: postgresql://localhost/gobby\n",
        )
        .unwrap();

        assert_eq!(
            postgres_database_url_from_bootstrap_file(&path)
                .unwrap()
                .as_deref(),
            Some("postgresql://localhost/gobby")
        );
    }

    #[test]
    fn postgres_database_url_malformed_yaml_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "database_url: [").unwrap();

        assert!(postgres_database_url_from_bootstrap_file(&path).is_err());
    }

    #[test]
    fn postgres_database_url_non_empty_scalar_yaml_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, "postgres\n").unwrap();

        assert!(postgres_database_url_from_bootstrap_file(&path).is_err());
    }

    #[test]
    fn reads_bootstrap_with_files_home() {
        let dir = tempdir().unwrap();
        let owner = dir.path().join("owner.yaml");
        fs::write(
            &owner,
            "datastore_mode: local\nfiles_home: /var/lib/gobby/files\ndaemon_port: 61234\n",
        )
        .unwrap();
        let owner_view = read_files_home_view_at(&owner).unwrap();
        assert_eq!(owner_view.datastore_mode, DatastoreMode::Local);
        assert_eq!(
            owner_view.files_home.as_deref(),
            Some(Path::new("/var/lib/gobby/files"))
        );
        assert_eq!(owner_view.hub_daemon_url, None);
        let owner_endpoint = read_daemon_endpoint_at(&owner).unwrap();
        assert_eq!(owner_endpoint.port, 61234);

        let remote = dir.path().join("remote.yaml");
        fs::write(
            &remote,
            "datastore_mode: remote\nhub_daemon_url: http://hub.example.test:60887/\n",
        )
        .unwrap();
        let remote_view = read_files_home_view_at(&remote).unwrap();
        assert_eq!(remote_view.datastore_mode, DatastoreMode::Remote);
        assert_eq!(
            remote_view.hub_daemon_url.as_deref(),
            Some("http://hub.example.test:60887")
        );

        let missing = dir.path().join("missing.yaml");
        let missing_view = read_files_home_view_at(&missing).unwrap();
        assert_eq!(missing_view.files_home, None);
        assert_eq!(missing_view.hub_daemon_url, None);
        assert_eq!(
            read_daemon_endpoint_at(&missing).unwrap(),
            DaemonEndpoint::default()
        );

        let relative = dir.path().join("relative.yaml");
        fs::write(&relative, "datastore_mode: local\nfiles_home: files\n").unwrap();
        assert!(read_files_home_view_at(&relative).is_err());

        let tilde = dir.path().join("tilde.yaml");
        fs::write(&tilde, "datastore_mode: local\nfiles_home: ~/files\n").unwrap();
        assert!(read_files_home_view_at(&tilde).is_err());
    }

    #[test]
    fn hub_bootstrap_defaults_ports_and_front_door() {
        let parsed = parse_hub_database_bootstrap("database_url: postgresql://x\n")
            .unwrap()
            .unwrap();
        assert_eq!(parsed.bind_host, "127.0.0.1");
        assert_eq!(parsed.daemon_port, DEFAULT_DAEMON_PORT);
        assert_eq!(parsed.websocket_port, DEFAULT_WEBSOCKET_PORT);
        assert_eq!(parsed.front_door, FrontDoorBootstrap::default());
        assert!(parsed.front_door.enabled);
    }

    #[test]
    fn hub_bootstrap_reads_front_door_block() {
        let parsed = parse_hub_database_bootstrap(
            "bind_host: '::1'\ndaemon_port: 61000\nwebsocket_port: 61001\n\
             front_door:\n  enabled: false\n  routes:\n    health: native\n    \
             terminal_ws: proxy\n    future_family: compare\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed.bind_host, "::1");
        assert_eq!((parsed.daemon_port, parsed.websocket_port), (61000, 61001));
        assert!(!parsed.front_door.enabled);
        assert_eq!(
            parsed.front_door.routes.get("health"),
            Some(&RouteBackend::Native)
        );
        assert_eq!(
            parsed.front_door.routes.get("terminal_ws"),
            Some(&RouteBackend::Proxy)
        );
        assert_eq!(
            parsed.front_door.routes.get("future_family"),
            Some(&RouteBackend::Compare)
        );
    }

    #[test]
    fn bootstrap_yaml_error_omits_parser_payload() {
        let marker = "synthetic_bootstrap_key_marker";
        let malformed = format!("{marker}: first\n{marker}: second\n");
        let error = parse_hub_database_bootstrap(&malformed).unwrap_err();
        for (style, rendered) in [
            ("plain", format!("{error}")),
            ("chain", format!("{error:#}")),
            ("debug", format!("{error:?}")),
        ] {
            assert!(
                !rendered.contains(marker),
                "{style} error prints the YAML key"
            );
            assert!(
                rendered.contains("invalid bootstrap YAML"),
                "{style}: {rendered}"
            );
        }
    }

    #[test]
    fn bootstrap_yaml_syntax_error_keeps_location() {
        let error = parse_hub_database_bootstrap("mode: [\n").unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.starts_with("invalid bootstrap YAML"), "{rendered}");
        assert!(
            rendered.contains("line") && rendered.contains("column"),
            "{rendered}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_file_permission_error_remains_distinct() {
        use std::os::unix::fs::PermissionsExt as _;

        // SAFETY: geteuid has no inputs and does not modify process state.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        assert!(read_hub_database_bootstrap_file(&path).unwrap().is_none());
        std::fs::write(&path, "mode: standalone\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let error = read_hub_database_bootstrap_file(&path).unwrap_err();
        let rendered = error.to_string();
        assert!(
            rendered.starts_with("failed to read Gobby bootstrap"),
            "{rendered}"
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied).to_string();
        assert!(
            rendered.to_lowercase().contains(&denied.to_lowercase()),
            "{rendered}"
        );
    }

    #[test]
    fn hub_bootstrap_rejects_bad_front_door() {
        for (contents, needle) in [
            (
                "front_door:\n  routes:\n    health: sideways\n",
                "front_door.routes.health",
            ),
            ("front_door:\n  enabled: maybe\n", "front_door.enabled"),
            ("front_door:\n  enable: false\n", "unknown keys: enable"),
            ("front_door: true\n", "must be a mapping"),
            (
                "front_door:\n  routes: [health]\n",
                "front_door.routes must be a mapping",
            ),
            (
                "front_door:\n  routes: \"\"\n",
                "front_door.routes must be a mapping",
            ),
            ("front_door:\n  tls:\n    mode: on\n", "front_door.tls.mode"),
            (
                "front_door:\n  tls:\n    mode: files\n    sans: ['0.0.0.0']\n",
                "unspecified address 0.0.0.0",
            ),
            (
                "front_door:\n  tls:\n    mode: self-signed\n    sans: ['::']\n",
                "unspecified address ::",
            ),
            (
                "front_door:\n  tls:\n    mode: self-signed\n    sans: hub\n",
                "front_door.tls.sans must be a list",
            ),
            (
                "front_door:\n  tls:\n    mode: self-signed\n    sans: ['']\n",
                "front_door.tls.sans entries",
            ),
            (
                "front_door:\n  tls:\n    mode: files\n    port: 1\n",
                "front_door.tls has unknown keys: port",
            ),
        ] {
            let error = parse_hub_database_bootstrap(contents)
                .unwrap_err()
                .to_string();
            assert!(error.contains(needle), "{contents:?} -> {error}");
        }
    }

    /// Mirrors `tests/config/test_bootstrap.py::test_front_door_enabled_matches_gcore`.
    #[test]
    fn front_door_enabled_matches_python() {
        for (literal, expected) in [
            ("true", Some(true)),
            ("yes", Some(true)),
            ("\"yes\"", Some(true)),
            ("On", Some(true)),
            ("false", Some(false)),
            ("no", Some(false)),
            ("'off'", Some(false)),
            ("FALSE", Some(false)),
            ("maybe", None),
            ("1", None),
        ] {
            let contents = format!("front_door:\n  enabled: {literal}\n");
            let parsed = parse_hub_database_bootstrap(&contents);
            match expected {
                Some(flag) => assert_eq!(
                    parsed.unwrap().unwrap().front_door.enabled,
                    flag,
                    "{literal}"
                ),
                None => assert!(parsed.is_err(), "{literal} should be rejected"),
            }
        }
    }

    const PUBLIC_HOST: &str = "100.64.0.10";

    /// Mirrors `tests/config/test_bootstrap.py::test_front_door_tls_default_and_refusal`.
    #[test]
    fn front_door_tls_default_and_refusal() {
        for (bind_host, front_door, expected) in [
            ("localhost", "", Some(TlsMode::Off)),
            (
                "127.0.0.1",
                "front_door:\n  enabled: true\n",
                Some(TlsMode::Off),
            ),
            (
                "::1",
                "front_door:\n  tls:\n    mode: \"off\"\n",
                Some(TlsMode::Off),
            ),
            (
                "localhost",
                "front_door:\n  tls:\n    mode: off\n",
                Some(TlsMode::Off),
            ),
            (
                "localhost",
                "front_door:\n  tls:\n    mode: false\n",
                Some(TlsMode::Off),
            ),
            (
                "localhost",
                "front_door:\n  tls:\n    mode: self-signed\n",
                Some(TlsMode::SelfSigned),
            ),
            (
                PUBLIC_HOST,
                "front_door:\n  tls:\n    mode: self-signed\n",
                Some(TlsMode::SelfSigned),
            ),
            (
                "0.0.0.0",
                "front_door:\n  tls:\n    mode: files\n",
                Some(TlsMode::Files),
            ),
            (PUBLIC_HOST, "", None),
            (PUBLIC_HOST, "front_door:\n  enabled: true\n", None),
            (
                PUBLIC_HOST,
                "front_door:\n  tls:\n    mode: \"off\"\n",
                None,
            ),
            ("0.0.0.0", "front_door:\n  tls:\n    mode: off\n", None),
            ("::", "front_door:\n  tls:\n    mode: false\n", None),
        ] {
            let contents = format!("bind_host: \"{bind_host}\"\n{front_door}");
            let parsed = parse_hub_database_bootstrap(&contents);
            match expected {
                Some(mode) => assert_eq!(
                    parsed.unwrap().unwrap().front_door.tls.mode,
                    mode,
                    "{contents:?}"
                ),
                None => {
                    let error = parsed.unwrap_err().to_string();
                    assert!(
                        error.contains("self-signed or files"),
                        "{contents:?} -> {error}"
                    );
                }
            }
        }
        let tls = parse_hub_database_bootstrap(&format!(
            "bind_host: {PUBLIC_HOST}\nfront_door:\n  tls:\n    mode: files\n    \
             cert: /etc/gobby/hub.crt\n    key: /etc/gobby/hub.key\n    \
             sans: [hub.example.test, 100.64.0.11, 'fd7a::1']\n"
        ))
        .unwrap()
        .unwrap()
        .front_door
        .tls;
        assert_eq!(
            tls,
            TlsBootstrap {
                mode: TlsMode::Files,
                cert: "/etc/gobby/hub.crt".to_owned(),
                key: "/etc/gobby/hub.key".to_owned(),
                sans: vec![
                    "hub.example.test".to_owned(),
                    "100.64.0.11".to_owned(),
                    "fd7a::1".to_owned(),
                ],
            }
        );
        assert_eq!(TlsBootstrap::default().cert, DEFAULT_FRONT_DOOR_CERT);
    }

    /// Mirrors `tests/config/test_bootstrap.py::test_disabled_front_door_is_loopback_only`.
    #[test]
    fn disabled_front_door_is_loopback_only() {
        for mode in [None, Some("off"), Some("self-signed"), Some("files")] {
            let tls = mode.map_or_else(String::new, |m| format!("  tls:\n    mode: \"{m}\"\n"));
            let public = format!("bind_host: {PUBLIC_HOST}\nfront_door:\n  enabled: false\n{tls}");
            let error = parse_hub_database_bootstrap(&public)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("front_door.enabled") && error.contains("loopback bind_host"),
                "{mode:?} -> {error}"
            );
            assert!(error.contains("enable the front door"), "{error}");

            for host in ["localhost", "127.0.0.1", "::1"] {
                let contents =
                    format!("bind_host: \"{host}\"\nfront_door:\n  enabled: false\n{tls}");
                let parsed = parse_hub_database_bootstrap(&contents).unwrap().unwrap();
                assert!(!parsed.front_door.enabled, "{host} {mode:?}");
            }
        }
        let error = parse_hub_database_bootstrap(&format!("bind_host: {PUBLIC_HOST}\n"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("self-signed or files"), "{error}");
    }

    #[test]
    fn backend_ports_offset() {
        assert_eq!(backend_ports(60887, 60888).unwrap(), (60987, 60988));
        assert!(backend_ports(65500, 60888).is_err());
    }
}
