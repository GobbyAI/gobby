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
