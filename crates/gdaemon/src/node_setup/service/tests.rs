use std::ffi::OsStr;
use std::path::Path;

use super::{NodeService, ServiceBackend};

#[test]
fn launch_agent_uses_install_paths_and_preserves_environment() {
    let service = NodeService::render(
        ServiceBackend::Launchd,
        Path::new("/Users/operator"),
        Path::new("/Volumes/Gobby & Tools/.gobby"),
        OsStr::new("/bin:/opt/<tools>"),
        Some(OsStr::new("/Volumes/Gobby & Tools/.gobby")),
    )
    .unwrap();

    assert_eq!(
        service.unit_path,
        Path::new("/Users/operator/Library/LaunchAgents/com.gobby.node.plist")
    );
    assert!(service.contents.contains("<string>com.gobby.node</string>"));
    assert!(service.contents.contains(
        "<string>/Volumes/Gobby &amp; Tools/.gobby/bin/gdaemon</string>\n    <string>serve</string>"
    ));
    assert!(
        service
            .contents
            .contains("<string>/bin:/opt/&lt;tools&gt;</string>")
    );
    assert!(
        service
            .contents
            .contains("<key>GOBBY_HOME</key><string>/Volumes/Gobby &amp; Tools/.gobby</string>")
    );
    assert!(
        service
            .contents
            .contains("<key>SuccessfulExit</key><false/>")
    );
    assert!(
        service
            .contents
            .contains("<key>ThrottleInterval</key><integer>10</integer>")
    );
    assert_eq!(
        service
            .contents
            .matches("/Volumes/Gobby &amp; Tools/.gobby/logs/node.log")
            .count(),
        2
    );
}

#[test]
fn systemd_unit_keeps_paths_and_environment_literal() {
    let service = NodeService::render(
        ServiceBackend::Systemd,
        Path::new("/home/operator"),
        Path::new("/home/operator/50% off/$gobby"),
        OsStr::new("/usr/bin:/x/%u:/opt/with \"quotes\""),
        None,
    )
    .unwrap();

    assert_eq!(
        service.unit_path,
        Path::new("/home/operator/.config/systemd/user/gobby-node.service")
    );
    assert!(
        service
            .contents
            .contains("ExecStart=\":/home/operator/50%% off/$gobby/bin/gdaemon\" serve\n")
    );
    assert!(
        service
            .contents
            .contains("Environment=\"PATH=/usr/bin:/x/%%u:/opt/with \\\"quotes\\\"\"\n")
    );
    assert!(
        service
            .contents
            .contains("Restart=on-failure\nRestartSec=10\n")
    );
    assert!(service.contents.contains("WantedBy=default.target\n"));
    assert!(!service.contents.contains("GOBBY_HOME="));
    assert!(!service.contents.contains("ProtectSystem="));
}

#[test]
fn refuses_values_the_service_managers_cannot_represent_safely() {
    assert!(
        NodeService::render(
            ServiceBackend::Systemd,
            Path::new("/home/operator"),
            Path::new("/home/operator/.gobby"),
            OsStr::new("/bin\nExecStart=unexpected"),
            None,
        )
        .is_err()
    );
    assert!(
        NodeService::render(
            ServiceBackend::Launchd,
            Path::new("/Users/operator"),
            Path::new("relative"),
            OsStr::new("/bin"),
            None,
        )
        .is_err()
    );
}
