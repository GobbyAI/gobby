use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::Dispatch;
use tracing_subscriber::{Registry, layer::SubscriberExt};

use super::StartupDiagnostics;
use crate::logging::{Format, Level, LogSettings, routed_layer};
use crate::startup::readiness::{
    ProbeError, ReadinessConfig, ReadinessProbes, RedactedSecret, run_readiness,
};

const FIXTURE_SECRET: &str = "fixture-password-do-not-log";

fn events(diagnostics: &StartupDiagnostics) -> anyhow::Result<Vec<Value>> {
    events_in(diagnostics, "daemon.log")
}

fn events_in(diagnostics: &StartupDiagnostics, file_name: &str) -> anyhow::Result<Vec<Value>> {
    let directory = tempfile::tempdir()?;
    let settings = LogSettings {
        level: Level::Debug,
        format: Format::Json,
        ..LogSettings::defaults(directory.path().to_owned())
    };
    let dispatch = Dispatch::new(Registry::default().with(routed_layer(settings)));
    tracing::dispatcher::with_default(&dispatch, || {
        diagnostics.emit();
        diagnostics.emit();
    });
    let path = directory.path().join(file_name);
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    assert!(!contents.contains(FIXTURE_SECRET));
    Ok(contents
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn assert_event(events: &[Value], level: &str, message: &str) {
    assert_eq!(events.len(), 1, "expected one {level} event: {events:?}");
    assert_eq!(events[0]["name"], "gobby.daemon");
    assert_eq!(events[0]["level"], level);
    assert_eq!(events[0]["message"], message);
}

#[derive(Default)]
struct RetryTwice(std::sync::atomic::AtomicUsize);

impl ReadinessProbes for RetryTwice {
    async fn postgres(&self) -> Result<bool, ProbeError> {
        Ok(self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2)
    }

    async fn qdrant(&self, _url: &str) -> bool {
        true
    }

    async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
        true
    }
}

#[tokio::test(start_paused = true)]
async fn startup_diagnostic_invalid_readiness_port_warns_once_per_start() -> anyhow::Result<()> {
    let diagnostics = StartupDiagnostics::default();
    let config = diagnostics.readiness_config(
        0,
        false,
        BTreeMap::from([
            (
                "databases.falkordb.port".to_owned(),
                FIXTURE_SECRET.to_owned(),
            ),
            (
                "databases.qdrant.url".to_owned(),
                "http://fixture:6333/".to_owned(),
            ),
        ]),
        Some(RedactedSecret::new(FIXTURE_SECRET.to_owned())),
    );
    assert_eq!(config.falkor_port, 16379);
    let probes = RetryTwice::default();
    run_readiness(&config, &probes)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(probes.0.load(std::sync::atomic::Ordering::Relaxed), 3);
    assert_event(
        &events(&diagnostics)?,
        "WARNING",
        "invalid port for config key \"databases.falkordb.port\": invalid digit found in string; using default 16379",
    );
    Ok(())
}

#[test]
fn startup_diagnostic_readiness_resolution_failure_warns_once_per_start() -> anyhow::Result<()> {
    let diagnostics = StartupDiagnostics::default();
    let config = diagnostics.readiness_config(
        0,
        true,
        BTreeMap::from([(
            "databases.qdrant.url".to_owned(),
            format!("$secret:{FIXTURE_SECRET}"),
        )]),
        None,
    );
    assert!(config.qdrant_url.is_none());
    assert_event(
        &events(&diagnostics)?,
        "WARNING",
        "failed to resolve config key \"databases.qdrant.url\": grant-issuance bug: unresolved secret marker reached the client",
    );
    Ok(())
}

#[tokio::test]
async fn startup_diagnostic_postgres_reports_unknown_sslmode() -> anyhow::Result<()> {
    let diagnostics = StartupDiagnostics::default();
    // The downstream PostgreSQL parser decodes the query token to `prefer`. The shared
    // sslmode reader sees its encoded spelling and leaves the choice to that parser.
    let url = format!("postgresql://fixture:{FIXTURE_SECRET}@127.0.0.1:9/test?sslmode=%70refer");
    let _pool = diagnostics.build_serve_pool(&url)?;
    assert_event(
        &events(&diagnostics)?,
        "DEBUG",
        "unrecognized PostgreSQL sslmode value `<redacted>`; using parser default",
    );
    Ok(())
}

#[tokio::test]
async fn startup_diagnostic_schema_connection_logs_tls_fallback() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        let (mut tls, _) = listener.accept().await?;
        let mut packet = [0; 8];
        tls.read_exact(&mut packet).await?;
        assert_eq!(u32::from_be_bytes(packet[4..].try_into()?), 80877103);
        tls.write_all(b"S").await?;
        drop(tls);
        let (mut plain, _) = listener.accept().await?;
        plain.read_exact(&mut packet).await?;
        assert_eq!(u32::from_be_bytes(packet[4..].try_into()?), 196608);
        Ok::<(), anyhow::Error>(())
    });
    let diagnostics = tokio::task::spawn_blocking(move || {
        let diagnostics = StartupDiagnostics::default();
        let url =
            format!("postgresql://fixture:{FIXTURE_SECRET}@127.0.0.1:{port}/test?sslmode=prefer");
        assert!(diagnostics.connect_postgres(&url).is_err());
        diagnostics
    });
    tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_event(
        &events(&diagnostics.await?)?,
        "DEBUG",
        "PostgreSQL sslmode=prefer TLS attempt failed; retrying without TLS: failed to connect to the Gobby PostgreSQL hub",
    );
    Ok(())
}

#[tokio::test]
async fn startup_diagnostic_tailscale_name_failure_warns_in_mcp_log() -> anyhow::Result<()> {
    use std::sync::Arc;

    use gobby_core::family::{
        ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel,
    };
    use gobby_core::tailscale;

    use crate::mcp::{runtime, surface::GatewayMount};

    let diagnostics = StartupDiagnostics::default();
    let dir = tempfile::tempdir()?;
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "mcp_exposure.mode".to_owned(),
            Value::from("tailnet"),
        )])),
    });
    let mut extensions = Extensions::new();
    extensions.insert(diagnostics.clone());
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: dir.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let missing = dir.path().join("tailscale");
    let _runtime = runtime::start(
        &ctx,
        "127.0.0.1",
        GatewayMount::Native,
        Arc::new(move || tailscale::node_name(&missing, tailscale::READ_TIMEOUT)),
    )
    .await;

    let events = events_in(&diagnostics, "mcp.log")?;
    assert_eq!(
        events.len(),
        1,
        "expected one Tailscale warning: {events:?}"
    );
    assert_eq!(events[0]["name"], "gobby.mcp");
    assert_eq!(events[0]["level"], "WARNING");
    assert_eq!(
        events[0]["message"],
        "/mcp exposure host not admitted; Tailscale node name unavailable"
    );
    Ok(())
}
