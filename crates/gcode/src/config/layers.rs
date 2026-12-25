#![allow(dead_code)]

use std::collections::HashMap;

#[cfg(feature = "ai")]
use gobby_core::ai::effective_config::{
    EffectiveConfigError, EffectiveConfigLayers, daemon_mode_layers,
};
use gobby_core::config::{ConfigSource, DaemonServedConfig};
use postgres::Client;

use super::runtime_contract::{HubConfigSnapshot, capture_hub_snapshot};
use super::services::ServiceConfigSource;

#[derive(Debug, Clone)]
pub(crate) struct ConfigLayers {
    daemon: Option<DaemonServedConfig>,
    mode: ConfigMode,
    hub_fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
enum ConfigMode {
    Daemon,
    Hub,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HubConfigCapture {
    DeferredBestEffort,
    ImmediateBestEffort,
    Required,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HubConfigCaptureStatus {
    Complete,
    Degraded,
}

pub(crate) fn read_config_layers() -> anyhow::Result<ConfigLayers> {
    #[cfg(feature = "ai")]
    {
        Ok(layers_from_daemon_result(daemon_mode_layers().map(Some)))
    }
    #[cfg(not(feature = "ai"))]
    {
        Ok(ConfigLayers {
            daemon: None,
            mode: ConfigMode::Hub,
            hub_fallback_reason: None,
        })
    }
}

#[cfg(feature = "ai")]
fn layers_from_daemon_result(
    result: Result<Option<EffectiveConfigLayers>, EffectiveConfigError>,
) -> ConfigLayers {
    match result {
        Ok(Some(daemon)) => {
            warn_for_unregistered_served_keys(&daemon);
            ConfigLayers {
                daemon: Some(daemon),
                mode: ConfigMode::Daemon,
                hub_fallback_reason: None,
            }
        }
        Ok(None) => ConfigLayers {
            daemon: None,
            mode: ConfigMode::Hub,
            hub_fallback_reason: Some(
                "daemon runtime mode returned no served configuration".to_string(),
            ),
        },
        Err(error) => ConfigLayers {
            daemon: None,
            mode: ConfigMode::Hub,
            hub_fallback_reason: Some(format!("daemon runtime configuration unavailable: {error}")),
        },
    }
}

fn warn_for_unregistered_served_keys(served: &DaemonServedConfig) {
    for key in served.served_keys() {
        if !gobby_core::config::is_registered_runtime_key(key) {
            log::warn!(
                "daemon served configuration key {key:?} that this gcode binary's compiled \
                 contract does not register; ignoring it — rebuild and reinstall gcode"
            );
        }
    }
}

pub(super) enum ServiceSource {
    Daemon {
        served: DaemonServedConfig,
        /// Resolved hub values for secret-reference keys the daemon never
        /// serves in plaintext. Read commands without service dependencies
        /// leave this absent.
        hub_secrets: Option<HubConfigSnapshot>,
        hits: HashMap<String, &'static str>,
    },
    Hub(HubConfigSnapshot),
}

impl ServiceSource {
    pub(super) fn new(
        conn: &mut Client,
        layers: &ConfigLayers,
        hub_capture: HubConfigCapture,
    ) -> anyhow::Result<(Self, Option<i64>, HubConfigCaptureStatus)> {
        match layers.mode {
            ConfigMode::Daemon => {
                let Some(served) = layers.daemon.clone() else {
                    anyhow::bail!("daemon configuration mode is missing its served snapshot");
                };
                let daemon_revision = served.revision();
                if hub_capture != HubConfigCapture::DeferredBestEffort {
                    return match capture_hub_snapshot(conn) {
                        Ok(snapshot) => match Self::daemon_with_snapshot(served, snapshot) {
                            Ok((source, revision)) => {
                                Ok((source, Some(revision), HubConfigCaptureStatus::Complete))
                            }
                            Err(error) => capture_failure(error, None, hub_capture),
                        },
                        Err(error) => capture_failure(error, None, hub_capture),
                    };
                }
                Ok((
                    Self::Daemon {
                        served,
                        hub_secrets: None,
                        hits: HashMap::new(),
                    },
                    Some(daemon_revision),
                    HubConfigCaptureStatus::Complete,
                ))
            }
            ConfigMode::Hub => match capture_hub_snapshot(conn) {
                Ok(snapshot) => {
                    if let Some(reason) = &layers.hub_fallback_reason {
                        log::warn!("{reason}; using PostgreSQL snapshot");
                    }
                    let revision = snapshot.revision();
                    Ok((
                        Self::hub(snapshot),
                        Some(revision),
                        HubConfigCaptureStatus::Complete,
                    ))
                }
                Err(error) => {
                    capture_failure(error, layers.hub_fallback_reason.as_deref(), hub_capture)
                }
            },
        }
    }

    pub(super) fn daemon_with_snapshot(
        served: DaemonServedConfig,
        snapshot: HubConfigSnapshot,
    ) -> anyhow::Result<(Self, i64)> {
        let daemon_revision = served.revision();
        anyhow::ensure!(
            snapshot.revision() == daemon_revision,
            "configuration revision mismatch: daemon={}, hub={}",
            daemon_revision,
            snapshot.revision()
        );
        Ok((
            Self::Daemon {
                served,
                hub_secrets: Some(snapshot),
                hits: HashMap::new(),
            },
            daemon_revision,
        ))
    }

    /// Served-only daemon source without a hub fall-through (tests).
    #[cfg(test)]
    pub(super) fn daemon(served: DaemonServedConfig) -> Self {
        Self::Daemon {
            served,
            hub_secrets: None,
            hits: HashMap::new(),
        }
    }

    pub(super) fn hub(snapshot: HubConfigSnapshot) -> Self {
        Self::Hub(snapshot)
    }

    fn empty_daemon() -> Self {
        Self::Daemon {
            served: DaemonServedConfig::new(0, std::collections::BTreeMap::new()),
            hub_secrets: None,
            hits: HashMap::new(),
        }
    }
}

impl ServiceConfigSource for ServiceSource {
    fn config_value(&mut self, key: &str) -> anyhow::Result<Option<String>> {
        match self {
            Self::Daemon {
                served,
                hub_secrets,
                hits,
            } => {
                if !gobby_core::config::is_registered_runtime_key(key) {
                    return Ok(None);
                }
                if let Some(value) = served.config_value(key) {
                    hits.insert(key.to_string(), "daemon");
                    return Ok(Some(value));
                }
                // The daemon never serves secret-bearing keys in plaintext;
                // resolve them datastore-side from a revision-coherent hub
                // snapshot captured on first need.
                if !gobby_core::config::is_secret_reference_key(key) {
                    return Ok(None);
                }
                let value = hub_secrets
                    .as_ref()
                    .and_then(|snapshot| snapshot.value(key))
                    .map(str::to_string);
                if value.is_some() {
                    hits.insert(key.to_string(), "config_store");
                }
                Ok(value)
            }
            Self::Hub(snapshot) => Ok(snapshot.value(key).map(str::to_string)),
        }
    }

    fn resolve_value(&mut self, value: &str) -> anyhow::Result<String> {
        gobby_core::config::reject_secret_marker(value)?;
        Ok(value.to_string())
    }

    fn hit_source(&self, key: &str) -> Option<&'static str> {
        match self {
            Self::Daemon { hits, .. } => hits.get(key).copied(),
            Self::Hub(snapshot) => snapshot.value(key).map(|_| "config_store"),
        }
    }
}

fn capture_failure(
    error: anyhow::Error,
    daemon_reason: Option<&str>,
    hub_capture: HubConfigCapture,
) -> anyhow::Result<(ServiceSource, Option<i64>, HubConfigCaptureStatus)> {
    if hub_capture == HubConfigCapture::Required {
        return Err(required_capture_error(error));
    }
    warn_capture_failure(daemon_reason, &error);
    Ok((
        ServiceSource::empty_daemon(),
        None,
        HubConfigCaptureStatus::Degraded,
    ))
}

fn warn_capture_failure(daemon_reason: Option<&str>, error: &anyhow::Error) {
    if super::runtime_contract::hub_capture_permission_denied(error) {
        log::warn!(
            "runtime configuration is unavailable to this scoped database role; using \
             defaults/env/grant-backed config because scoped roles intentionally cannot read config_store \
             values or secret material directly"
        );
    } else if let Some(reason) = daemon_reason {
        log::warn!(
            "{reason}; PostgreSQL runtime configuration capture also failed; using \
             defaults/env/grant-backed config: {error:#}"
        );
    } else {
        log::warn!(
            "PostgreSQL runtime configuration capture failed; using defaults/env/grant-backed config: \
             {error:#}"
        );
    }
}

fn required_capture_error(error: anyhow::Error) -> anyhow::Error {
    if super::runtime_contract::hub_capture_permission_denied(&error) {
        error.context(
            "required runtime configuration cannot be read directly by this scoped database role; \
             embedding-backed indexing and doctor require the Gobby daemon \
             runtime-configuration route",
        )
    } else {
        error.context(
            "required runtime configuration is unavailable; embedding-backed indexing and doctor \
             require a reachable Gobby daemon runtime-configuration route",
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    #[cfg(feature = "ai")]
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[cfg(feature = "ai")]
    use super::layers_from_daemon_result;
    use super::{
        ConfigLayers, ConfigMode, HubConfigCapture, HubConfigCaptureStatus, ServiceSource,
        capture_failure, warn_for_unregistered_served_keys,
    };
    use crate::config::services::{
        ServiceConfigSource, resolve_embedding_config_details_from_service_source,
    };
    use gobby_core::config::{DaemonServedConfig, embedding_keys};

    fn served(
        values: impl IntoIterator<Item = (&'static str, &'static str)>,
    ) -> DaemonServedConfig {
        DaemonServedConfig::new(
            7,
            values
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn scoped_connection(purpose: &str) -> postgres::Client {
        let database_url = crate::test_env::postgres_test_database_url(purpose);
        let mut connection =
            gobby_core::postgres::connect_readwrite(&database_url).expect("test database");
        connection
            .batch_execute("SET ROLE gobby_gcode_capability")
            .expect("assume scoped gcode capability role");
        connection
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn scoped_ai_config_falls_back_without_a_refused_read() {
        use gobby_core::ai_context::{AiContext, PostgresAiConfigSource};
        use gobby_core::config::{ConfigSource, DaemonOrPrimary};

        let mut conn = scoped_connection("scoped AI configuration");
        conn.batch_execute("BEGIN READ ONLY").unwrap();
        let revision = gobby_core::postgres::read_config_revision(&mut conn).unwrap();
        let daemon = gobby_core::config::DaemonServedConfig::new(
            revision,
            [("ai.embeddings.model".to_owned(), "served-model".to_owned())].into(),
        );
        let primary =
            PostgresAiConfigSource::new(&mut conn, |value: &str, _: &mut postgres::Client| {
                Ok(value.to_owned())
            });
        let mut source = DaemonOrPrimary::DaemonWithSecrets(daemon, primary);
        assert_eq!(source.config_value("ai.embeddings.api_key"), None);
        assert_eq!(
            source.config_value("ai.embeddings.model").as_deref(),
            Some("served-model")
        );
        let context = AiContext::resolve(None, &mut source);
        assert_eq!(
            context.bindings.embed.model.as_deref(),
            Some("served-model")
        );
        assert!(context.bindings.embed.api_key.is_none());
        // A swallowed permission error still aborts the transaction.
        assert!(
            conn.simple_query("SELECT 1").is_ok(),
            "the scoped lookup must leave the transaction usable"
        );
        conn.batch_execute("ROLLBACK").unwrap();
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn readable_ai_config_uses_the_stored_value() {
        use gobby_core::ai_context::PostgresAiConfigSource;
        use gobby_core::config::ConfigSource;

        let database_url = crate::test_env::postgres_test_database_url("readable AI configuration");
        let mut conn = gobby_core::postgres::connect_readwrite(&database_url).unwrap();
        conn.batch_execute(
            r#"BEGIN;
             CREATE TEMP TABLE config_store (key text PRIMARY KEY, value text);
             INSERT INTO config_store VALUES ('ai.embeddings.model', '"stored-model"');
             GRANT SELECT (key, value) ON config_store TO gobby_gcode_capability"#,
        )
        .unwrap();
        for (role, expected) in [
            ("RESET ROLE", Some("stored-model")),
            (
                "SET LOCAL ROLE gobby_gcode_capability",
                Some("stored-model"),
            ),
            (
                "RESET ROLE; REVOKE SELECT (key) ON config_store FROM gobby_gcode_capability;
                 SET LOCAL ROLE gobby_gcode_capability",
                None,
            ),
            ("RESET ROLE", Some("stored-model")),
        ] {
            conn.batch_execute(role).unwrap();
            let mut source =
                PostgresAiConfigSource::new(&mut conn, |value: &str, _: &mut postgres::Client| {
                    Ok(value.to_owned())
                });
            assert_eq!(
                source.config_value("ai.embeddings.model").as_deref(),
                expected
            );
            assert_eq!(source.config_store_available(), expected.is_some());
            conn.simple_query("SELECT 1").unwrap();
        }
        conn.batch_execute("ROLLBACK").unwrap();
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn scoped_hub_capture_degrades_once_for_best_effort_reads() {
        install_capture_logger();
        crate::test_env::clear_captured_logs();
        let mut connection = scoped_connection("best-effort scoped hub capture");
        let layers = ConfigLayers {
            daemon: None,
            mode: ConfigMode::Hub,
            hub_fallback_reason: Some("daemon runtime configuration unavailable".to_string()),
        };

        let (source, revision, status) = ServiceSource::new(
            &mut connection,
            &layers,
            HubConfigCapture::ImmediateBestEffort,
        )
        .expect("scoped reads degrade without local credential fallback");

        assert!(matches!(source, ServiceSource::Daemon { .. }));
        assert_eq!(revision, None);
        assert_eq!(status, HubConfigCaptureStatus::Degraded);
        let warnings = captured_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("scoped database role"));
        assert!(warnings[0].contains("defaults/env/grant-backed config"));
        assert!(!warnings[0].contains("database corruption"));
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn arbitrary_hub_capture_failure_degrades_with_one_warning() {
        install_capture_logger();
        crate::test_env::clear_captured_logs();

        let (source, revision, status) = capture_failure(
            anyhow::anyhow!("connection refused"),
            Some("daemon runtime configuration unavailable"),
            HubConfigCapture::ImmediateBestEffort,
        )
        .expect("best-effort reads tolerate every runtime capture failure");

        assert!(matches!(source, ServiceSource::Daemon { .. }));
        assert_eq!(revision, None);
        assert_eq!(status, HubConfigCaptureStatus::Degraded);
        let warnings = captured_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("daemon runtime configuration unavailable"));
        assert!(warnings[0].contains("connection refused"));
        assert!(warnings[0].contains("defaults/env/grant-backed config"));
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn scoped_daemon_capture_discards_served_services_for_best_effort_reads() {
        install_capture_logger();
        crate::test_env::clear_captured_logs();
        let mut connection = scoped_connection("best-effort scoped daemon capture");
        let layers = ConfigLayers {
            daemon: Some(served([(
                "databases.qdrant.url",
                "http://daemon-qdrant.example",
            )])),
            mode: ConfigMode::Daemon,
            hub_fallback_reason: None,
        };

        let (source, revision, status) = ServiceSource::new(
            &mut connection,
            &layers,
            HubConfigCapture::ImmediateBestEffort,
        )
        .expect("hybrid reads degrade instead of mixing served and local config");

        assert!(matches!(source, ServiceSource::Daemon { .. }));
        assert_eq!(revision, None);
        assert_eq!(status, HubConfigCaptureStatus::Degraded);
        assert_eq!(captured_warnings().len(), 1);
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn scoped_required_capture_names_daemon_route() {
        install_capture_logger();
        crate::test_env::clear_captured_logs();
        let mut connection = scoped_connection("required scoped hub capture");
        let layers = ConfigLayers {
            daemon: None,
            mode: ConfigMode::Hub,
            hub_fallback_reason: Some("daemon runtime configuration unavailable".to_string()),
        };

        let error = match ServiceSource::new(&mut connection, &layers, HubConfigCapture::Required) {
            Ok(_) => panic!("required runtime config must reject direct scoped capture"),
            Err(error) => error,
        };
        let message = format!("{error:#}");

        assert!(message.contains("scoped database role"));
        assert!(message.contains("daemon runtime-configuration route"));
        assert!(captured_warnings().is_empty());
    }

    fn spawn_served_config() -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind served-config daemon");
        let address = listener.local_addr().expect("served-config daemon address");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept served-config request");
            let mut request = [0_u8; 4096];
            let request_len = stream
                .read(&mut request)
                .expect("read served-config request");
            let request = String::from_utf8_lossy(&request[..request_len]);
            assert!(request.starts_with("GET /api/config/effective HTTP/1.1"));
            let body = r#"{"revision":7,"config":{"contract.unknown.key":"served-value"}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("write served-config response");
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    #[serial_test::serial]
    fn daemon_service_source_uses_only_served_values() {
        {
            let mut source = ServiceSource::daemon(served([(
                "databases.qdrant.url",
                "http://daemon.example:6333",
            )]));
            assert_eq!(
                source
                    .config_value("databases.qdrant.url")
                    .expect("resolve daemon value")
                    .as_deref(),
                Some("http://daemon.example:6333")
            );
        }

        let mut source = ServiceSource::daemon(served([(
            "databases.qdrant.url",
            "http://daemon.example:6333",
        )]));
        assert_eq!(
            source
                .config_value("databases.qdrant.url")
                .expect("resolve daemon value")
                .as_deref(),
            Some("http://daemon.example:6333")
        );

        let mut source = ServiceSource::daemon(served([]));
        assert_eq!(
            source
                .config_value("databases.qdrant.url")
                .expect("ignore routing value")
                .as_deref(),
            None
        );
    }

    #[test]
    fn daemon_service_source_without_hub_keeps_secret_keys_absent() {
        let mut source =
            ServiceSource::daemon(served([("databases.falkordb.host", "falkordb.example")]));

        // Secret-reference keys are never served; without a hub fall-through
        // they stay absent instead of erroring or leaking a reference.
        assert_eq!(
            source
                .config_value("databases.falkordb.password")
                .expect("secret key without hub degrades to absent"),
            None
        );
        assert_eq!(
            source
                .config_value(embedding_keys::AI_API_KEY)
                .expect("secret key without hub degrades to absent"),
            None
        );
        // Non-secret served values keep resolving.
        assert_eq!(
            source
                .config_value("databases.falkordb.host")
                .expect("served value")
                .as_deref(),
            Some("falkordb.example")
        );
    }

    #[test]
    #[serial_test::serial]
    fn daemon_service_source_preserves_served_env_patterns() {
        let mut source =
            ServiceSource::daemon(served([("databases.qdrant.url", "${ROUTING_ENV}")]));
        let value = source
            .config_value("databases.qdrant.url")
            .expect("read daemon value")
            .expect("daemon value");

        temp_env::with_var("ROUTING_ENV", Some("direct"), || {
            assert_eq!(
                source.resolve_value(&value).expect("preserve daemon value"),
                "${ROUTING_ENV}"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn daemon_service_source_fails_closed_for_missing_values() {
        {
            let mut source = ServiceSource::daemon(served([(
                "databases.qdrant.url",
                "http://bundle.example:6333",
            )]));

            assert_eq!(
                source
                    .config_value("databases.qdrant.url")
                    .expect("resolve bundle value")
                    .as_deref(),
                Some("http://bundle.example:6333")
            );
            assert_eq!(
                source
                    .config_value("databases.qdrant.api_key")
                    .expect("secret key fails closed"),
                None
            );
        }
    }

    fn captured_warnings() -> Vec<String> {
        crate::test_env::captured_logs(log::Level::Warn)
    }

    fn install_capture_logger() {
        crate::test_env::clear_captured_logs();
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn daemon_service_source_warns_for_served_keys_missing_from_the_compiled_contract() {
        install_capture_logger();
        crate::test_env::clear_captured_logs();

        let source = served([("contract.unknown.key", "served-value")]);
        warn_for_unregistered_served_keys(&source);
        let warning = captured_warnings()
            .iter()
            .find(|message| message.contains("contract.unknown.key"))
            .cloned()
            .expect("stale-binary warning names the served key");
        assert!(warning.contains("rebuild and reinstall gcode"));
        assert!(
            !warning.contains("served-value"),
            "warning must not leak the served value"
        );

        crate::test_env::clear_captured_logs();
        warn_for_unregistered_served_keys(&served([]));
        assert!(
            captured_warnings()
                .iter()
                .all(|message| !message.contains("served configuration key"))
        );
    }

    #[test]
    #[cfg(feature = "ai")]
    #[serial_test::serial(serial_db)]
    fn read_config_layers_warns_for_unregistered_served_keys() {
        install_capture_logger();
        crate::test_env::clear_captured_logs();

        let home = tempfile::tempdir().expect("temporary gobby home");
        fs::write(
            home.path().join("bootstrap.yaml"),
            "api_key: served-config-token\n",
        )
        .expect("write API key");
        let (daemon_url, daemon) = spawn_served_config();
        // Fetch through the explicit-argument seam: read_config_layers()
        // consults gcore's process-global runtime-mode and effective-config
        // caches, which earlier tests in this binary may have initialized —
        // that would bypass the spawned server and hang its one-shot accept.
        let layers = temp_env::with_var("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None::<&str>, || {
            gobby_core::ai::effective_config::daemon_mode_layers_at(&daemon_url, home.path())
                .expect("fetch daemon-served config layers")
        });
        daemon.join().expect("served-config daemon thread");
        layers_from_daemon_result(Ok(Some(layers)));

        let warning = captured_warnings()
            .iter()
            .find(|message| message.contains("contract.unknown.key"))
            .cloned()
            .expect("read_config_layers emits the stale-binary warning");
        assert!(warning.contains("rebuild and reinstall gcode"));
        assert!(!warning.contains("served-value"));
    }

    #[test]
    fn embedding_details_attribute_served_values_to_daemon() {
        let mut source = ServiceSource::daemon(served([
            (embedding_keys::AI_PROVIDER, "openai"),
            (embedding_keys::AI_API_BASE, "https://daemon.example/v1"),
            (embedding_keys::AI_MODEL, "served-embed"),
        ]));

        let details = resolve_embedding_config_details_from_service_source(&mut source)
            .expect("resolve embedding details")
            .expect("embedding details");

        assert_eq!(details.source, "daemon");
        assert_eq!(details.config.model, "served-embed");
    }
}
