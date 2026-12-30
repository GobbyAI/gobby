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
