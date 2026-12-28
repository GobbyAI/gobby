use super::*;
use std::net::TcpListener;
use std::sync::mpsc;

/// Only ever sent to a socket that never answers; the assertions below
/// prove it never reaches an error message.
const SILENT_SERVER_TEST_PASSWORD: &str = "silent-server-test-password";

#[test]
fn password_authentication_failure_requires_sqlstate() {
    let error = anyhow::anyhow!("password authentication failed for user \"gobby\"");
    assert!(!is_password_authentication_failure(&error));
}

#[test]
fn grant_rehandshake_failure_reports_indexed_path_loss() {
    let error = indexed_path_lost_after_rehandshake(anyhow::anyhow!(
        "password authentication failed for managed agent"
    ));

    assert_eq!(
        error.to_string(),
        "indexed path lost after grant rehandshake"
    );
    assert!(format!("{error:#}").contains("password authentication failed for managed agent"));
}

#[test]
fn lock_timeout_sqlstate_is_55p03() {
    assert_eq!(
        postgres::error::SqlState::LOCK_NOT_AVAILABLE.code(),
        "55P03"
    );
}

#[test]
fn connection_config_enforces_gobby_application_name() -> anyhow::Result<()> {
    let config =
        connection_config("postgresql://localhost/gobby?application_name=operator-supplied")?;

    assert_eq!(config.get_application_name(), Some(GOBBY_APPLICATION_NAME));
    Ok(())
}

#[test]
fn connection_config_preserves_managed_agent_application_name() -> anyhow::Result<()> {
    let managed = "gobby-agent-a158f699-2c1d-44d8-b438-633d7ad8f8db";
    let config = connection_config(&format!(
        "postgresql://localhost/gobby?application_name={managed}"
    ))?;

    assert_eq!(config.get_application_name(), Some(managed));
    Ok(())
}

#[test]
fn connection_config_defaults_connect_timeout_to_five_seconds() -> anyhow::Result<()> {
    let config = connection_config("postgresql://localhost/gobby")?;

    assert_eq!(
        config.get_connect_timeout().copied(),
        Some(Duration::from_secs(5))
    );
    Ok(())
}

#[test]
fn connection_config_preserves_explicit_connect_timeout() -> anyhow::Result<()> {
    let config = connection_config("postgresql://localhost/gobby?connect_timeout=17")?;

    assert_eq!(
        config.get_connect_timeout().copied(),
        Some(Duration::from_secs(17))
    );
    Ok(())
}

#[test]
fn connection_config_dials_localhost_on_numeric_loopback() -> anyhow::Result<()> {
    // #22412: a `localhost` dial tried ::1 first and self-connected.
    let config = connection_config("postgresql://LocalHost:60891/gobby")?;
    assert_eq!(config.get_hosts(), [Host::Tcp("LocalHost".to_string())]);
    assert_eq!(
        config.get_hostaddrs(),
        ["127.0.0.1".parse::<std::net::IpAddr>()?]
    );

    // Names stay resolvable, and an explicit hostaddr wins.
    let named = connection_config("postgresql://db.example/gobby")?;
    assert!(named.get_hostaddrs().is_empty());
    let mixed = connection_config("postgresql://localhost,db.example/gobby")?;
    assert!(mixed.get_hostaddrs().is_empty());
    let explicit = connection_config("postgresql://localhost/gobby?hostaddr=10.0.0.5")?;
    assert_eq!(
        explicit.get_hostaddrs(),
        ["10.0.0.5".parse::<std::net::IpAddr>()?]
    );
    Ok(())
}

#[test]
fn managed_agent_connection_requires_matching_role_and_application_identity() {
    let execution_id = "11111111-1111-4111-8111-111111112003";
    let compact_id = "11111111111141118111111111112003";
    let valid = format!(
        "postgresql://gobby_agent_{compact_id}_2:secret@localhost/gobby?\
         application_name=gobby-agent-{execution_id}"
    );
    assert!(is_managed_agent_connection(&valid));

    let operator = format!(
        "postgresql://gobby:secret@localhost/gobby?application_name=gobby-agent-{execution_id}"
    );
    assert!(!is_managed_agent_connection(&operator));

    let mismatched = format!(
        "postgresql://gobby_agent_{compact_id}_2:secret@localhost/gobby?\
         application_name=gobby-agent-22222222-2222-4222-8222-222222222222"
    );
    assert!(!is_managed_agent_connection(&mismatched));

    let missing_application =
        format!("postgresql://gobby_agent_{compact_id}_2:secret@localhost/gobby");
    assert!(!is_managed_agent_connection(&missing_application));
}

#[test]
fn attached_validation_is_non_destructive() {
    let mut conn = vec!["existing-state"];

    let checks = run_schema_validator(&mut conn, |conn| {
        assert_eq!(conn.as_slice(), ["existing-state"]);
        conn.push("validator-ran");
        vec![SchemaCheck {
            object_name: "consumer_table".to_string(),
            check_kind: "table exists".to_string(),
            passed: true,
            detail: None,
        }]
    });

    assert_eq!(conn, vec!["existing-state", "validator-ran"]);
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].object_name, "consumer_table");
    assert!(checks[0].passed);
}

#[test]
fn schema_validator_is_domain_supplied() {
    let mut domain_objects = ["domain_symbols", "domain_bm25_idx"].into_iter();

    let checks = run_schema_validator(&mut domain_objects, |objects| {
        objects
            .map(|object_name| SchemaCheck {
                object_name: object_name.to_string(),
                check_kind: "consumer supplied".to_string(),
                passed: true,
                detail: None,
            })
            .collect::<Vec<_>>()
    });

    assert_eq!(
        checks
            .iter()
            .map(|check| check.object_name.as_str())
            .collect::<Vec<_>>(),
        vec!["domain_symbols", "domain_bm25_idx"]
    );
}

#[test]
fn sslmode_parser_selects_tls_modes() {
    let require = "postgresql://user:pass@localhost/db?sslmode=require"
        .parse::<postgres::Config>()
        .expect("parse require");
    let disable = "postgresql://user:pass@localhost/db?sslmode=disable"
        .parse::<postgres::Config>()
        .expect("parse disable");

    assert_eq!(require.get_ssl_mode(), SslMode::Require);
    assert_eq!(disable.get_ssl_mode(), SslMode::Disable);
}

#[test]
fn sslmode_debug_redacts_mis_split_userinfo() {
    let (_, records) = crate::test_log::capture(|| {
        requested_ssl_mode("postgresql://user:?sslmode=fixture-password@localhost/db")
    });

    assert_eq!(
        records
            .iter()
            .map(crate::test_log::Captured::line)
            .collect::<Vec<_>>(),
        ["DEBUG: unrecognized PostgreSQL sslmode value `<redacted>`; using parser default"]
    );
}

#[test]
fn quoted_verify_sslmodes_normalize_for_postgres_parser() {
    assert_eq!(
        requested_ssl_mode("postgresql://localhost/db?sslmode='verify-full'"),
        Some(RequestedSslMode::VerifyFull)
    );
    assert_eq!(
        normalize_sslmode_for_parser("postgresql://localhost/db?sslmode='prefer'&x=1"),
        "postgresql://localhost/db?sslmode=prefer&x=1"
    );
    assert_eq!(
        normalize_sslmode_for_parser("postgresql://localhost/db?sslmode='verify-ca'&x=1"),
        "postgresql://localhost/db?sslmode=require&x=1"
    );
    assert_eq!(
        normalize_sslmode_for_parser("host=localhost sslmode='prefer' dbname=gobby"),
        "host=localhost sslmode=prefer dbname=gobby"
    );
    assert_eq!(
        normalize_sslmode_for_parser("host=localhost sslmode='verify-full' dbname=gobby"),
        "host=localhost sslmode=require dbname=gobby"
    );
    assert_eq!(
        normalize_sslmode_for_parser(
            "host=localhost password='my pass' sslmode='verify-ca' dbname=gobby"
        ),
        "host=localhost password='my pass' sslmode=require dbname=gobby"
    );
    assert_eq!(
        requested_ssl_mode("host=localhost password='my pass' sslmode='verify-full'"),
        Some(RequestedSslMode::VerifyFull)
    );
}

#[test]
fn tls_connector_construction_unverified_disables_peer_verification() -> anyhow::Result<()> {
    let builder = tls_connector_builder(TlsConnectorMode::Unverified)?;
    assert_eq!(builder.verify_mode, SslVerifyMode::NONE);
    assert!(!builder.disables_hostname_verification);

    let _connector = tls_connector(TlsConnectorMode::Unverified)?;
    Ok(())
}

#[test]
fn tls_connector_construction_verify_ca_keeps_peer_verification_without_hostname()
-> anyhow::Result<()> {
    let builder = tls_connector_builder(TlsConnectorMode::VerifyCa)?;
    assert_eq!(builder.verify_mode, SslVerifyMode::PEER);
    assert!(builder.disables_hostname_verification);

    let _connector = tls_connector(TlsConnectorMode::VerifyCa)?;
    Ok(())
}

#[test]
fn tls_connector_construction_verify_full_keeps_peer_and_hostname_verification()
-> anyhow::Result<()> {
    let builder = tls_connector_builder(TlsConnectorMode::VerifyFull)?;
    assert_eq!(builder.verify_mode, SslVerifyMode::PEER);
    assert!(!builder.disables_hostname_verification);

    let _connector = tls_connector(TlsConnectorMode::VerifyFull)?;
    Ok(())
}

/// A server that accepts the TCP connection and never answers the startup
/// message is the #22412 shape: the socket is ESTABLISHED at once, so the
/// `connect_timeout` that only guards `connect_socket` never fires.
#[test]
fn silent_server_connect_fails_within_bound() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the silent server");
    let port = listener.local_addr().expect("silent server address").port();
    let (release_sender, release_receiver) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut accepted = Vec::new();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            accepted.push(stream);
            // One connect plus one post-timeout TCP probe per sslmode below.
            if accepted.len() == 4 {
                break;
            }
        }
        // Hold every accepted socket open, unanswered, until the test ends.
        let _ = release_receiver.recv();
        drop(accepted);
    });

    for sslmode in ["disable", "require"] {
        let database_url = format!(
            "postgresql://gobby:{SILENT_SERVER_TEST_PASSWORD}@127.0.0.1:{port}\
             /gobby?sslmode={sslmode}&connect_timeout=1"
        );
        let (result_sender, result_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = result_sender.send(connect_readonly(&database_url));
        });

        let outcome = result_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| {
                panic!("sslmode={sslmode} connect must fail closed, not hang past its bound")
            });
        let error = outcome
            .err()
            .unwrap_or_else(|| panic!("sslmode={sslmode} silent server cannot hand back a client"));
        let message = format!("{error:#}");
        assert!(
            message.contains("did not answer the startup handshake"),
            "sslmode={sslmode} error must name the unanswered startup handshake: {message}"
        );
        assert!(
            message.contains("tcp_probe_after_timeout=reachable, stalled after TCP"),
            "sslmode={sslmode} the listening server must probe as TCP-reachable: {message}"
        );
        assert!(
            message.contains("127.0.0.1") && message.contains(&port.to_string()),
            "sslmode={sslmode} error must name host and port: {message}"
        );
        assert!(
            !message.contains(SILENT_SERVER_TEST_PASSWORD),
            "sslmode={sslmode} error must not carry credentials: {message}"
        );
    }

    drop(release_sender);
}

#[test]
fn handshake_timeout_message_reports_the_post_timeout_tcp_probe() {
    let bound = Duration::from_secs(5);
    let prefix = "the Gobby PostgreSQL hub at localhost:60891 did not answer the startup \
                  handshake within 5.0s; tcp_probe_after_timeout=";
    let cases = [
        (
            RequestedSslMode::Disable,
            TcpProbe::Reachable,
            "reachable, stalled after TCP (startup or authentication)",
        ),
        (
            RequestedSslMode::Require,
            TcpProbe::Reachable,
            "reachable, stalled after TCP (TLS negotiation, startup or authentication)",
        ),
        (
            RequestedSslMode::Prefer,
            TcpProbe::Reachable,
            "reachable, stalled after TCP (TLS negotiation, startup or authentication)",
        ),
        (
            RequestedSslMode::Disable,
            TcpProbe::Unreachable("Connection refused (os error 61)".to_string()),
            "unreachable (Connection refused (os error 61))",
        ),
        (
            RequestedSslMode::Disable,
            TcpProbe::NotApplicable,
            "not_applicable (unix socket)",
        ),
        (
            RequestedSslMode::Disable,
            TcpProbe::Unknown("probe did not finish within 1.0s".to_string()),
            "unknown (probe did not finish within 1.0s)",
        ),
    ];
    for (mode, probe, suffix) in cases {
        assert_eq!(
            handshake_timeout_message("localhost:60891", bound, mode, &probe),
            format!("{prefix}{suffix}"),
            "mode={mode:?} probe={probe:?}"
        );
    }
}

#[test]
fn tcp_probe_reports_a_closed_port_unreachable() {
    // Bind then drop, so the port is known free and nothing is listening on it.
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("reserve a free port")
        .port();
    let config = connection_config(&format!(
        "postgresql://gobby@127.0.0.1:{port}/gobby?sslmode=disable"
    ))
    .expect("parse the probe config");
    assert!(
        matches!(probe_tcp_after_timeout(config), TcpProbe::Unreachable(_)),
        "a closed port must probe as unreachable"
    );
}

#[test]
fn tcp_probe_budget_covers_a_stalled_resolver() {
    // Stand in for a DNS lookup that cannot finish until its caller returns.
    let (release, blocked) = mpsc::channel::<()>();
    let probe = probe_within(TCP_PROBE_TIMEOUT, move || {
        let _ = blocked.recv();
        TcpProbe::Reachable
    });
    drop(release);
    assert_eq!(
        probe,
        TcpProbe::Unknown("probe did not finish within 1.0s".to_string())
    );
}
