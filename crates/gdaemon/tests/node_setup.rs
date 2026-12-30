#![cfg(unix)]

mod node_setup_support;

use gobby_daemon::node_commands::CONTRACT_VERSION;
use node_setup_support::NodeSandbox;
use serde_json::{Value, json};

#[test]
fn release_info_reports_version_and_contract_without_python() {
    let sandbox = NodeSandbox::new();
    let output = sandbox
        .daemon()
        .args(["node", "release-info", "--json"])
        .output()
        .expect("run gdaemon without a toolchain");
    sandbox.assert_no_toolchain();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({
            "release": env!("CARGO_PKG_VERSION"), "contract": CONTRACT_VERSION,
        })
    );
}

#[test]
fn enroll_refuses_insecure_transport() {
    let sandbox = NodeSandbox::new();
    for (hub, flags, expected) in [
        (
            "http://127.0.0.1:8",
            &["--fingerprint", "sha256:00"][..],
            "--fingerprint",
        ),
        ("http://hub.example", &[][..], "--insecure"),
    ] {
        let output = sandbox
            .daemon()
            .args([
                "node",
                "enroll",
                "--hub",
                hub,
                "--email",
                "node@example.test",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{error}");
        assert!(!sandbox.home().join("bootstrap.yaml").exists());
        assert!(!sandbox.home().join("tls/hub.pem").exists());
        sandbox.assert_no_toolchain();
    }
}

#[test]
fn enroll_refuses_rehome_and_local_bootstrap() {
    let sandbox = NodeSandbox::new();
    let bootstrap = sandbox.home().join("bootstrap.yaml");
    for (original, expected) in [
        ("datastore_mode: local\n", "fresh GOBBY_HOME"),
        (
            "datastore_mode: remote\nhub_daemon_url: https://old.example\n",
            "never re-homes",
        ),
    ] {
        std::fs::write(&bootstrap, original).unwrap();
        let output = sandbox
            .daemon()
            .args([
                "node",
                "enroll",
                "--hub",
                "https://new.example",
                "--email",
                "node@example.test",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{error}");
        assert_eq!(std::fs::read_to_string(&bootstrap).unwrap(), original);
        assert!(!sandbox.home().join("tls/hub.pem").exists());
        sandbox.assert_no_toolchain();
    }
}

#[tokio::test]
async fn enroll_creates_node_bootstrap_without_python() {
    use std::convert::Infallible;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;

    use gobby_core::api_key_format;
    use gobby_core::bootstrap::{RunMode, parse_hub_database_bootstrap};
    use gobby_daemon::front_door::tls::{fingerprint, server_config};
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use uuid::Uuid;

    let sandbox = NodeSandbox::new();
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let pem = cert.pem();
    let fingerprint = fingerprint(pem.as_bytes()).unwrap();
    let config = server_config(pem.as_bytes(), key_pair.serialize_pem().as_bytes()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = format!("https://{}", listener.local_addr().unwrap());
    let key_id = Uuid::new_v4();
    let expected_key = api_key_format::generate();
    let key = expected_key.clone();
    let stub = tokio::spawn(async move {
        let tls = TlsAcceptor::from(Arc::new(config));
        let (discovery, _) = listener.accept().await.unwrap();
        drop(tls.accept(discovery).await.unwrap());
        let (enroll, _) = listener.accept().await.unwrap();
        let enroll = tls.accept(enroll).await.unwrap();
        let service = service_fn(|request: Request<Incoming>| {
            let key = key.clone();
            async move {
                assert_eq!(request.method(), "POST");
                assert_eq!(request.uri().path(), "/api/auth/keys/bootstrap");
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let body = serde_json::from_slice::<Value>(&body).unwrap();
                assert_eq!(body["email"], "node@example.test");
                assert!(
                    body["password"]
                        .as_str()
                        .is_some_and(|value| value == "fixture-only-password")
                );
                assert_eq!(body["label"], "Test node");
                let reply = json!({
                    "key_id": key_id,
                    "user_id": Uuid::new_v4(),
                    "machine_id": body["machine_id"],
                    "key": key,
                    "hint": api_key_format::hint(&key),
                });
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(reply.to_string()))))
            }
        });
        let _ = http1::Builder::new()
            .serve_connection(TokioIo::new(enroll), service)
            .await;
    });

    let mut command = tokio::process::Command::from(sandbox.daemon());
    let mut child = command
        .args([
            "node",
            "enroll",
            "--hub",
            &hub,
            "--email",
            "node@example.test",
            "--fingerprint",
            &fingerprint,
            "--label",
            "Test node",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"fixture-only-password\n")
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("enrollment process timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    tokio::time::timeout(Duration::from_secs(2), stub)
        .await
        .unwrap()
        .unwrap();
    sandbox.assert_no_toolchain();

    let home = sandbox.home();
    let bootstrap = home.join("bootstrap.yaml");
    let bootstrap_text = std::fs::read_to_string(&bootstrap).unwrap();
    let parsed = parse_hub_database_bootstrap(&bootstrap_text)
        .unwrap()
        .unwrap();
    assert_eq!(parsed.mode, RunMode::Node);
    assert_eq!(parsed.hub_daemon_url.as_deref(), Some(hub.as_str()));
    assert!(
        parsed
            .api_key
            .as_deref()
            .is_some_and(|value| value == expected_key.as_str())
    );
    assert!(bootstrap_text.contains(&key_id.to_string()));
    let pin = home.join("tls/hub.pem");
    assert_eq!(
        gobby_daemon::front_door::tls::fingerprint(&std::fs::read(&pin).unwrap()).unwrap(),
        fingerprint
    );
    let machine = home.join("machine_id");
    assert!(Uuid::parse_str(std::fs::read_to_string(&machine).unwrap().trim()).is_ok());
    for path in [bootstrap, pin, machine] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}
