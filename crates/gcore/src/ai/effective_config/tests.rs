use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;

use super::*;
use crate::ai_context::{AiConfigSource, NoPrimaryAiConfigSource};
use crate::config::{
    AiCapability, ConfigSource, DaemonOrPrimary, DaemonServedConfig, is_machine_config_key,
    resolve_capability_binding, resolve_embedding_config_from_binding, secret_marker_prefix,
};
use crate::local_token::AUTHORIZATION_HEADER;
use crate::test_http::{
    RequestHandle, read_http_request, spawn_json_response, spawn_json_response_with_status,
};

fn temp_home() -> TempDir {
    tempfile::tempdir().expect("temp gobby home")
}

/// Env override guard on the crate-wide `TEST_ENV_LOCK`, keeping this test
/// process on exactly one env lock so overrides can never interleave with
/// the other guarded env-mutating tests in this binary.
struct EnvVarsGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvVarsGuard {
    fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
        let lock = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let saved = vars
            .iter()
            .map(|(name, _)| (*name, std::env::var_os(name)))
            .collect();
        // SAFETY: TEST_ENV_LOCK serializes every env mutation in this test
        // process, and the guard restores the saved values before releasing
        // the lock.
        unsafe {
            for (name, value) in vars {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for EnvVarsGuard {
    fn drop(&mut self) {
        // SAFETY: the guard still holds TEST_ENV_LOCK while restoring the
        // original values.
        unsafe {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

fn has_header(request: &str, name: &str, value: &str) -> bool {
    request.lines().any(|line| {
        let Some((header_name, header_value)) = line.split_once(':') else {
            return false;
        };
        header_name.eq_ignore_ascii_case(name) && header_value.trim() == value
    })
}

fn join_request(handle: RequestHandle) -> String {
    handle
        .join()
        .expect("server thread")
        .expect("captured request")
}

fn served(values: impl IntoIterator<Item = (&'static str, &'static str)>) -> DaemonServedConfig {
    DaemonServedConfig::new(
        7,
        values
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
    )
}

fn spawn_delayed_json_response(delay: Duration) -> std::io::Result<(String, RequestHandle)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept()?;
        let request = read_http_request(&mut stream)?;
        thread::sleep(delay);
        let body = r#"{"revision":7,"config":{}}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )?;
        Ok(request)
    });
    Ok((base_url, handle))
}

fn spawn_stalled_json_body(delay: Duration) -> std::io::Result<(String, RequestHandle)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept()?;
        let request = read_http_request(&mut stream)?;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\nConnection: close\r\n\r\n"
        )?;
        stream.flush()?;
        thread::sleep(delay);
        Ok(request)
    });
    Ok((base_url, handle))
}

fn spawn_truncated_json_body() -> std::io::Result<(String, RequestHandle)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept()?;
        let request = read_http_request(&mut stream)?;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{{}}"
        )?;
        Ok(request)
    });
    Ok((base_url, handle))
}

#[test]
#[serial_test::serial]
fn fetch_carries_bearer_and_parses_effective_config_envelope() {
    let _env_guard = EnvVarsGuard::set(&[
        ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
        ("GOBBY_AGENT_API_TOKEN", None),
    ]);
    let home = temp_home();
    fs::write(
        home.path().join("bootstrap.yaml"),
        "api_key: effective-token\n",
    )
    .expect("write API key");
    let (base_url, request) = spawn_json_response(
        r#"{"revision":7,"config":{"ai.embeddings.model":"nomic-embed-text","databases.postgres.dsn":"postgresql://daemon/gobby"}}"#,
    )
    .expect("spawn daemon");

    let mut daemon = daemon_mode_layers_at(&base_url, home.path()).expect("fetch effective config");

    assert_eq!(
        daemon.config_value("ai.embeddings.model").as_deref(),
        Some("nomic-embed-text")
    );
    assert_eq!(daemon.revision(), 7);
    let request = join_request(request);
    assert!(request.starts_with(&format!("GET {EFFECTIVE_CONFIG_PATH} HTTP/1.1")));
    assert!(has_header(
        &request,
        AUTHORIZATION_HEADER,
        "Bearer effective-token"
    ));
}

#[test]
#[serial_test::serial]
fn transport_and_non_success_statuses_are_sanitized_hard_errors() {
    let _env_guard = EnvVarsGuard::set(&[
        ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
        ("GOBBY_AGENT_API_TOKEN", None),
    ]);
    let home = temp_home();

    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve unused port");
    let unreachable = format!("http://{}", listener.local_addr().expect("local address"));
    drop(listener);
    let error = daemon_mode_layers_at(&unreachable, home.path())
        .err()
        .unwrap_or_else(|| panic!("transport must hard fail"));
    assert_eq!(
        error,
        EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Unreachable,
        }
    );
    assert!(!error.to_string().contains(&unreachable));

    let invalid_url = "not a daemon URL";
    let error =
        fetch_daemon_served_config_at_with_timeout(invalid_url, None, Duration::from_millis(20))
            .err()
            .unwrap_or_else(|| panic!("invalid URL must hard fail"));
    assert_eq!(
        error,
        EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Other,
        }
    );
    assert!(!error.to_string().contains(invalid_url));

    for status in [401, 500] {
        let (base_url, request) =
            spawn_json_response_with_status(status, "sensitive error body").expect("spawn daemon");
        let error = daemon_mode_layers_at(&base_url, home.path())
            .err()
            .unwrap_or_else(|| panic!("status must hard fail"));
        assert_eq!(error, EffectiveConfigError::HttpStatus { status });
        assert!(!error.to_string().contains("sensitive error body"));
        join_request(request);
    }
}

#[test]
fn loopback_timeout_is_bounded_and_categorized() {
    assert_eq!(EFFECTIVE_CONFIG_TIMEOUT, Duration::from_secs(5));

    let (base_url, request) =
        spawn_delayed_json_response(Duration::from_millis(20)).expect("spawn delayed daemon");
    fetch_daemon_served_config_at_with_timeout(&base_url, None, Duration::from_secs(2))
        .expect("response within timeout");
    join_request(request);

    let (base_url, request) =
        spawn_delayed_json_response(Duration::from_millis(100)).expect("spawn delayed daemon");
    let error =
        fetch_daemon_served_config_at_with_timeout(&base_url, None, Duration::from_millis(10))
            .err()
            .unwrap_or_else(|| panic!("response after timeout must fail"));
    assert_eq!(
        error,
        EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Timeout,
        }
    );
    assert!(!error.to_string().contains(&base_url));
    let _ = request.join().expect("delayed daemon thread");
}

#[test]
fn success_with_stalled_or_truncated_body_is_transport_failure() {
    let (base_url, request) =
        spawn_stalled_json_body(Duration::from_millis(100)).expect("spawn stalled daemon");
    let error =
        fetch_daemon_served_config_at_with_timeout(&base_url, None, Duration::from_millis(10))
            .err()
            .unwrap_or_else(|| panic!("stalled response body must fail"));
    assert_eq!(
        error,
        EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Timeout,
        }
    );
    join_request(request);

    let (base_url, request) = spawn_truncated_json_body().expect("spawn truncated daemon");
    let error =
        fetch_daemon_served_config_at_with_timeout(&base_url, None, Duration::from_millis(100))
            .err()
            .unwrap_or_else(|| panic!("truncated response body must fail"));
    assert!(matches!(error, EffectiveConfigError::Transport { .. }));
    join_request(request);
}

#[test]
#[serial_test::serial]
fn success_with_invalid_json_or_missing_envelope_is_protocol_failure() {
    let _env_guard = EnvVarsGuard::set(&[
        ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
        ("GOBBY_AGENT_API_TOKEN", None),
    ]);
    let home = temp_home();

    for body in ["sensitive-response-body", "{}", r#"{"config":{}}"#] {
        let (base_url, request) = spawn_json_response(body).expect("spawn daemon");
        let error = daemon_mode_layers_at(&base_url, home.path())
            .err()
            .unwrap_or_else(|| panic!("protocol must be strict"));
        assert!(matches!(
            error,
            EffectiveConfigError::Protocol { status: 200, .. }
        ));
        let display = error.to_string();
        assert!(display.contains("HTTP 200"));
        assert!(!display.contains(body));
        join_request(request);
    }
}

#[test]
#[serial_test::serial]
fn served_secret_or_environment_references_are_contract_failures() {
    let secret_value = format!("{}embedding_model", secret_marker_prefix());
    let cases = [
        (
            "ai.embeddings.model",
            secret_value.as_str(),
            "unresolved secret reference",
        ),
        (
            "ai.embeddings.query_prefix",
            "${PRIVATE_QUERY_PREFIX}",
            "unresolved environment reference",
        ),
    ];

    for (key, value, reason) in cases {
        assert!(
            is_machine_config_key(key),
            "the value-level backstop must be tested behind a machine-exportable key"
        );
        let values = BTreeMap::from([(key.to_string(), value.to_string())]);
        let error = validate_served_values(&values)
            .err()
            .unwrap_or_else(|| panic!("contract must be strict"));
        assert!(matches!(error, EffectiveConfigError::Contract { .. }));
        let display = error.to_string();
        assert!(display.contains(key));
        assert!(display.contains(reason));
        assert!(!display.contains(value));
    }
}

#[test]
#[serial_test::serial]
fn malformed_local_yaml_after_fetch_keeps_daemon_mode_without_routing() {
    let _env_guard = EnvVarsGuard::set(&[
        ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
        ("GOBBY_AGENT_API_TOKEN", None),
    ]);
    let home = temp_home();
    fs::write(home.path().join("grant-backed config"), "ai: [malformed")
        .expect("write malformed grant-backed yaml");
    let (base_url, request) =
        spawn_json_response(r#"{"revision":7,"config":{"ai.embeddings.model":"served-model"}}"#)
            .expect("spawn daemon");

    let mut daemon =
        daemon_mode_layers_at(&base_url, home.path()).expect("malformed local yaml is soft");

    assert_eq!(
        daemon.config_value("ai.embeddings.model").as_deref(),
        Some("served-model")
    );
    join_request(request);
}

#[test]
fn daemon_dsn_trims_available_value_and_propagates_failed_state() {
    let available = EffectiveConfigState::Available(served([(
        "databases.postgres.dsn",
        "  postgresql://daemon/gobby  ",
    )]));
    assert_eq!(
        daemon_dsn_from_state(&available).expect("available dsn"),
        Some("postgresql://daemon/gobby".to_string())
    );
    let blank = EffectiveConfigState::Available(served([("databases.postgres.dsn", "   ")]));
    assert_eq!(daemon_dsn_from_state(&blank).expect("blank dsn"), None);

    let failed = EffectiveConfigState::Failed(EffectiveConfigError::Protocol {
        status: 200,
        reason: "missing config envelope",
    });
    assert!(matches!(
        daemon_dsn_from_state(&failed),
        Err(EffectiveConfigError::Protocol { status: 200, .. })
    ));
}

#[test]
fn daemon_source_from_layers_does_not_need_a_primary() {
    let mut daemon_source =
        ai_source_from_daemon_layers::<NoPrimaryAiConfigSource>(Ok(served([(
            "ai.embeddings.model",
            "daemon-model",
        )])))
        .expect("daemon source");
    assert_eq!(
        daemon_source.config_value("ai.embeddings.model").as_deref(),
        Some("daemon-model")
    );
}

#[test]
fn daemon_source_resolves_served_binding_and_embedding_settings_end_to_end() {
    let daemon = served([
        ("ai.embeddings.provider", "openai"),
        ("ai.embeddings.api_base", "https://daemon.example/v1"),
        ("ai.embeddings.model", "served-embed"),
        ("ai.embeddings.query_prefix", "search:"),
    ]);
    let mut source: AiConfigSource<DaemonOrPrimary<NoPrimaryAiConfigSource>> =
        AiConfigSource::with_primary(DaemonOrPrimary::Daemon(daemon));

    let binding = resolve_capability_binding(&mut source, AiCapability::Embed);
    assert_eq!(binding.provider.as_deref(), Some("openai"));
    assert_eq!(
        binding.api_base.as_deref(),
        Some("https://daemon.example/v1")
    );
    assert_eq!(binding.model.as_deref(), Some("served-embed"));

    let embedding =
        resolve_embedding_config_from_binding(&mut source, &binding).expect("embedding config");
    assert_eq!(embedding.model, "served-embed");
    assert_eq!(embedding.query_prefix.as_deref(), Some("search:"));
}

#[test]
fn daemon_mode_layers_surface_fetch_errors() {
    let calls = Cell::new(0);
    let error = daemon_mode_layers_for(|| {
        calls.set(calls.get() + 1);
        Err(EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Other,
        })
    })
    .err()
    .unwrap_or_else(|| panic!("fetch errors stay typed"));

    assert!(matches!(
        error,
        EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Other
        }
    ));
    assert_eq!(calls.get(), 1);
}

#[test]
fn cached_state_is_cloneable() {
    let failed = EffectiveConfigState::Failed(EffectiveConfigError::Transport {
        kind: EffectiveConfigTransportKind::Unreachable,
    });
    assert!(matches!(
        failed.clone(),
        EffectiveConfigState::Failed(EffectiveConfigError::Transport { .. })
    ));

    let map = BTreeMap::from([("ai.embeddings.model".to_string(), "served".to_string())]);
    let state = EffectiveConfigState::Available(DaemonServedConfig::new(7, map));
    assert!(matches!(state.clone(), EffectiveConfigState::Available(_)));
}

fn write_fresh_effective_cache(home: &std::path::Path, revision: i64) {
    let grants = home.join("grants");
    fs::create_dir_all(&grants).expect("grant dir");
    fs::write(
        grants.join("effective-config.json"),
        format!(r#"{{"revision":{revision},"config":{{"ai.embeddings.dim":"768"}}}}"#),
    )
    .expect("cache");
}

#[test]
fn fresh_effective_cache_serves_within_ttl_without_a_revision_source() {
    let home = temp_home();
    write_fresh_effective_cache(home.path(), 7);
    let config = read_fresh_effective_cache(home.path()).expect("cached config");
    assert_eq!(config.revision(), 7);
}

const TEST_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test";
const LIVE_HUB: &str = "postgresql://gobby:gobby@localhost:60891/gobby";

/// The one environment read of this file: `DATABASE_URL` through the shared guard entry.
fn database_url_from(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, gobby_test_support::hub_guard::DbUrlError> {
    gobby_test_support::hub_guard::database_url_with_env(env)
}

#[test]
fn database_url_comes_from_the_shared_entry() {
    use gobby_test_support::hub_guard::DbUrlError;
    let only_database_url = |name: &str| (name == "DATABASE_URL").then(|| TEST_HUB.to_string());
    assert_eq!(
        database_url_from(&only_database_url),
        Ok(TEST_HUB.to_string())
    );
    let live_hub = |name: &str| (name == "DATABASE_URL").then(|| LIVE_HUB.to_string());
    assert!(matches!(
        database_url_from(&live_hub),
        Err(DbUrlError::Refused(_))
    ));
}

/// The test hub from the process environment, or `None` after printing a skip line.
#[cfg(feature = "postgres")]
fn test_database_url() -> Option<String> {
    match database_url_from(&|name| std::env::var(name).ok()) {
        Ok(url) => Some(url),
        Err(gobby_test_support::hub_guard::DbUrlError::Unset) => {
            eprintln!("DATABASE_URL is unset; skipping revision cache test");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

#[cfg(feature = "postgres")]
#[test]
fn fresh_effective_cache_drops_when_postgres_revision_differs() {
    let Some(url) = test_database_url() else {
        return;
    };
    let config = url.parse::<postgres::Config>().expect("test DSN");
    struct RevisionSchema {
        conn: postgres::Client,
        name: String,
    }
    impl Drop for RevisionSchema {
        fn drop(&mut self) {
            if let Err(error) = self
                .conn
                .batch_execute(&format!("DROP SCHEMA \"{}\" CASCADE", self.name))
            {
                if std::thread::panicking() {
                    eprintln!("revision schema cleanup failed: {error}");
                } else {
                    panic!("revision schema cleanup failed: {error}");
                }
            }
        }
    }
    let mut fixture = RevisionSchema {
        conn: crate::postgres::connect_readwrite(&url).expect("test postgres"),
        name: format!("gcode_cache_revision_{}", uuid::Uuid::new_v4().simple()),
    };
    // This cache test needs only config_state, independently of public schema
    // provisioning by a gcode runner (which now selects a different database).
    fixture.conn.batch_execute(&format!(
        "CREATE SCHEMA \"{0}\"; CREATE TABLE \"{0}\".config_state (id boolean PRIMARY KEY, revision bigint NOT NULL); INSERT INTO \"{0}\".config_state VALUES (true, 41)",
        fixture.name,
    )).expect("revision fixture schema");
    let options = format!(
        "{} -csearch_path={}",
        config.get_options().unwrap_or(""),
        fixture.name
    );
    let url = if let Ok(mut uri) = reqwest::Url::parse(&url) {
        if let Some(query) = uri.query().map(|query| query.replace('+', "%2B")) {
            uri.set_query(Some(&query));
        }
        let pairs: Vec<(String, String)> = uri
            .query_pairs()
            .filter(|(key, _)| key != "options")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        uri.set_query(None);
        uri.query_pairs_mut()
            .extend_pairs(pairs)
            .append_pair("options", &options);
        // libpq-style URI parsing percent-decodes options but does not treat
        // form-encoded '+' as a space.
        let query = uri
            .query()
            .expect("fixture options query")
            .replace('+', "%20");
        uri.set_query(Some(&query));
        uri.to_string()
    } else {
        format!(
            "{url} options='{}'",
            options.replace('\\', "\\\\").replace('\'', "\\'")
        )
    };
    let mut conn = crate::postgres::connect_readonly(&url).expect("revision fixture connection");
    let current = crate::postgres::read_config_revision(&mut conn).expect("revision");
    let home = temp_home();
    fs::write(
        home.path().join("bootstrap.yaml"),
        format!(
            "database_url: {}\n",
            serde_json::to_string(&url).expect("fixture DSN YAML string")
        ),
    )
    .expect("bootstrap");
    write_fresh_effective_cache(home.path(), current);
    assert_eq!(
        read_fresh_effective_cache(home.path()).map(|config| config.revision()),
        Some(current)
    );
    write_fresh_effective_cache(home.path(), current.saturating_add(1));
    assert!(read_fresh_effective_cache(home.path()).is_none());
}

/// Answers one request. Sends the listener's name and whether it was sent a bearer token
/// before answering, and never the token itself.
fn answer_once(
    name: &'static str,
    status: &'static str,
    headers: String,
    body: &'static str,
    sender: std::sync::mpsc::Sender<(&'static str, bool)>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a listener");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept a request");
        let request = read_http_request(&mut stream).expect("read the request");
        let bearer = request
            .lines()
            .take_while(|line| !line.is_empty())
            .any(|line| {
                line.split_once(':')
                    .is_some_and(|(header, _)| header.eq_ignore_ascii_case(AUTHORIZATION_HEADER))
            });
        sender.send((name, bearer)).expect("record the request");
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("answer the request");
    });
    url
}

/// The effective-config fetch carries the daemon token, so it must not follow a
/// redirect to another origin, even one that differs only by port.
#[test]
fn effective_config_fetch_does_not_follow_redirects() {
    let (sender, requests) = std::sync::mpsc::channel();
    let target = answer_once(
        "target",
        "200 OK",
        String::new(),
        r#"{"revision":7,"config":{"ai.embeddings.model":"nomic-embed-text"}}"#,
        sender.clone(),
    );
    let daemon = answer_once(
        "daemon",
        "302 Found",
        format!("location: {target}{EFFECTIVE_CONFIG_PATH}\r\n"),
        "",
        sender,
    );

    let result = fetch_daemon_served_config_at_with_timeout(
        &daemon,
        Some("synthetic-token"),
        Duration::from_secs(2),
    );

    let error = result.err();
    assert_eq!(
        (error, requests.try_iter().collect::<Vec<_>>()),
        (
            Some(EffectiveConfigError::HttpStatus { status: 302 }),
            vec![("daemon", true)]
        ),
        "(error returned, whether each listener was sent the bearer token)"
    );
}
