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
    use std::os::unix::fs::PermissionsExt;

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
        std::fs::set_permissions(&bootstrap, std::fs::Permissions::from_mode(0o600)).unwrap();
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

#[test]
fn enroll_refuses_unsafe_local_inputs_before_networking() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    for (relative, setup, expected) in [
        ("", "writable directory", "home"),
        ("tls", "writable directory", "tls"),
        ("tls", "linked directory", "tls"),
        ("bootstrap.yaml", "linked file", "bootstrap.yaml"),
        ("bootstrap.yaml", "readable file", "bootstrap.yaml"),
        ("machine_id", "linked file", "machine_id"),
    ] {
        let sandbox = NodeSandbox::new();
        let target = tempfile::tempdir().unwrap();
        let home = sandbox.home();
        let path = home.join(relative);
        match setup {
            "writable directory" => {
                fs::create_dir_all(&path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
            }
            "linked directory" => symlink(target.path(), &path).unwrap(),
            "linked file" => {
                let file = target.path().join("input");
                fs::write(&file, "fixture\n").unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
                symlink(file, &path).unwrap();
            }
            "readable file" => {
                fs::write(&path, "{}\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            _ => unreachable!(),
        }
        let output = sandbox
            .daemon()
            .args([
                "node",
                "enroll",
                "--hub",
                "https://example.invalid",
                "--email",
                "node@example.test",
            ])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{setup}: {relative}");
        assert!(stderr.contains(expected), "{setup}: {stderr}");
        assert!(!stderr.contains("--fingerprint"), "{setup}: {stderr}");
        assert!(output.stdout.is_empty(), "{setup}: {relative}");
        sandbox.assert_no_toolchain();
    }
}

#[tokio::test]
async fn enroll_creates_node_bootstrap_without_python() {
    enroll_with_tls(false).await;
}

#[tokio::test]
async fn enroll_revokes_new_key_when_pin_publication_fails() {
    enroll_with_tls(true).await;
}

async fn enroll_with_tls(pin_collision: bool) {
    use std::convert::Infallible;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use gobby_core::api_key_format;
    use gobby_core::bootstrap::{RunMode, parse_hub_database_bootstrap};
    use gobby_core::durable_file::durable_replace;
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
    let home = std::fs::canonicalize(sandbox.home()).unwrap();
    let bootstrap = home.join("bootstrap.yaml");
    let pin = home.join(format!("tls/hub-{key_id}.pem"));
    let prior = pin_collision.then(|| {
        let prior_id = Uuid::new_v4();
        let prior_key = api_key_format::generate();
        let prior_pin = home.join("tls/hub.pem");
        std::fs::create_dir_all(home.join("tls")).unwrap();
        durable_replace(&prior_pin, pem.as_bytes(), 0o600).unwrap();
        durable_replace(&pin, b"existing certificate file", 0o600).unwrap();
        let document = format!(
            "datastore_mode: remote\nhub_daemon_url: {hub}\napi_key: {prior_key}\napi_key_id: {prior_id}\nhub_cert: {}\n",
            prior_pin.display()
        );
        durable_replace(&bootstrap, document.as_bytes(), 0o600).unwrap();
        (document, prior_pin)
    });
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
    let stub = tokio::spawn(async move {
        let tls = TlsAcceptor::from(Arc::new(config));
        let (discovery, _) = listener.accept().await.unwrap();
        drop(tls.accept(discovery).await.unwrap());
        let (enroll, _) = listener.accept().await.unwrap();
        let enroll = tls.accept(enroll).await.unwrap();
        let service = service_fn(|request: Request<Incoming>| {
            let key = key.clone();
            let request_number = observed.fetch_add(1, Ordering::Relaxed);
            async move {
                if request_number == 1 && pin_collision {
                    assert_eq!(request.method(), "POST");
                    assert_eq!(request.uri().path(), "/api/auth/login");
                    request.into_body().collect().await.unwrap();
                    return Ok(Response::builder()
                        .header("set-cookie", "gobby_session=fixture; Path=/")
                        .body(Full::new(Bytes::new()))
                        .unwrap());
                }
                if request_number == 2 && pin_collision {
                    assert_eq!(request.method(), "DELETE");
                    assert_eq!(request.uri().path(), format!("/api/auth/keys/{key_id}"));
                    assert_eq!(request.headers()["cookie"], "gobby_session=fixture");
                    return Ok(Response::builder()
                        .status(204)
                        .body(Full::new(Bytes::new()))
                        .unwrap());
                }
                assert_eq!(request_number, 0);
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
    if let Some((document, prior_pin)) = prior {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "pin collision must fail enrollment"
        );
        assert!(stderr.contains("the new key was revoked"), "{stderr}");
        let expected_stdout = format!("Hub certificate fingerprint: {fingerprint}\n");
        assert!(
            output.stdout == expected_stdout.as_bytes(),
            "pin collision must emit only the public certificate fingerprint"
        );
        tokio::time::timeout(Duration::from_secs(2), stub)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests.load(Ordering::Relaxed), 3);
        assert!(
            std::fs::read_to_string(&bootstrap).unwrap() == document,
            "prior bootstrap changed after the pin collision"
        );
        assert_eq!(std::fs::read(&prior_pin).unwrap(), pem.as_bytes());
        assert_eq!(std::fs::read(&pin).unwrap(), b"existing certificate file");
        sandbox.assert_no_toolchain();
        return;
    }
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

    assert_eq!(requests.load(Ordering::Relaxed), 1);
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
    assert_eq!(
        parsed.hub_cert.as_deref().map(std::path::Path::new),
        Some(pin.as_path())
    );
    assert_eq!(
        gobby_daemon::front_door::tls::fingerprint(&std::fs::read(&pin).unwrap()).unwrap(),
        fingerprint
    );
    let machine = home.join("machine_id");
    assert!(Uuid::parse_str(std::fs::read_to_string(&machine).unwrap().trim()).is_ok());
    for path in [&bootstrap, &pin, &machine] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    // The legacy writer publishes its own pin and changes the bootstrap field.
    let native_pin = std::fs::read(&pin).unwrap();
    let legacy_pin = home.join("tls/hub.pem");
    std::fs::write(&legacy_pin, &pem).unwrap();
    std::fs::set_permissions(&legacy_pin, std::fs::Permissions::from_mode(0o600)).unwrap();
    let legacy_bootstrap =
        bootstrap_text.replace(pin.to_str().unwrap(), legacy_pin.to_str().unwrap());
    std::fs::write(&bootstrap, &legacy_bootstrap).unwrap();
    assert_eq!(std::fs::read(&pin).unwrap(), native_pin);
    std::fs::remove_file(&pin).unwrap();
    let legacy = parse_hub_database_bootstrap(&std::fs::read_to_string(&bootstrap).unwrap())
        .unwrap()
        .unwrap();
    assert!(
        gobby_daemon::state::NodeServices::prepare(&legacy, &bootstrap, &home)
            .unwrap()
            .is_some()
    );
}
