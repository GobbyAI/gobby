//! The dev UI port read from bootstrap.yaml.

use super::parse_hub_database_bootstrap;

/// Python's `BootstrapConfig.ui_port` defaults to `DEFAULT_UI_PORT = 60889`
/// (`src/gobby/config/bootstrap.py:38`, `:103`) and reads an explicit `ui_port`
/// key (`src/gobby/config/bootstrap.py:247`).
#[test]
fn ui_port_absent_and_explicit() {
    let absent = parse_hub_database_bootstrap("database_url: postgresql://x\n")
        .unwrap()
        .unwrap();
    assert_eq!(
        absent.ui_port, 60889,
        "absent ui_port takes Python's default"
    );

    let explicit = parse_hub_database_bootstrap("database_url: postgresql://x\nui_port: 61889\n")
        .unwrap()
        .unwrap();
    assert_eq!(explicit.ui_port, 61889, "explicit ui_port is read");
    assert_eq!(
        explicit.daemon_port,
        super::DEFAULT_DAEMON_PORT,
        "ui_port does not move the daemon port"
    );
}
