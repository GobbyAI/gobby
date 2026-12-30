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

#[tokio::test]
async fn installs_the_systemd_user_unit_and_only_advises_about_linger() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::control::{BackendProgram, LingerStatus, install_with};

    let home = tempfile::tempdir().unwrap();
    let service = NodeService::render(
        ServiceBackend::Systemd,
        home.path(),
        &home.path().join(".gobby"),
        OsStr::new("/usr/bin"),
        None,
    )
    .unwrap();
    let commands = home.path().join("commands");
    let systemctl = home.path().join("systemctl");
    let loginctl = home.path().join("loginctl");
    fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${0%/*}/commands\"\n",
    )
    .unwrap();
    fs::write(
        &loginctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${0%/*}/commands\"\nprintf 'Linger=no\\n'\n",
    )
    .unwrap();
    for executable in [&systemctl, &loginctl] {
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let result = install_with(
        &service,
        BackendProgram::Systemd {
            systemctl: &systemctl,
            loginctl: &loginctl,
            user: "operator",
            runtime_dir: None,
        },
        Duration::from_secs(3),
    )
    .await
    .unwrap();

    assert_eq!(result, LingerStatus::Disabled);
    assert_eq!(
        fs::read_to_string(&service.unit_path).unwrap(),
        service.contents
    );
    assert_eq!(
        fs::metadata(&service.unit_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    assert_eq!(
        fs::read_to_string(commands).unwrap(),
        "--user daemon-reload\n--user enable gobby-node.service\n--user restart gobby-node.service\nshow-user --property=Linger -- operator\n"
    );
}

#[tokio::test]
async fn bootstraps_the_launch_agent_after_an_unloaded_result() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::control::{BackendProgram, LingerStatus, install_with};

    let home = tempfile::tempdir().unwrap();
    let gobby_home = home.path().join("Gobby & Tools");
    let service = NodeService::render(
        ServiceBackend::Launchd,
        home.path(),
        &gobby_home,
        OsStr::new("/usr/bin"),
        Some(gobby_home.as_os_str()),
    )
    .unwrap();
    let launchctl = home.path().join("launchctl");
    fs::write(
        &launchctl,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"${0%/*}/commands\"\nif [ \"$1\" = bootout ]; then\n  printf 'No such process\\n' >&2\n  exit 3\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o700)).unwrap();

    let result = install_with(
        &service,
        BackendProgram::Launchd {
            launchctl: &launchctl,
            domain: "gui/502",
        },
        Duration::from_secs(3),
    )
    .await
    .unwrap();

    assert_eq!(result, LingerStatus::NotApplicable);
    assert!(gobby_home.join("logs").is_dir());
    assert_eq!(
        fs::read_to_string(home.path().join("commands")).unwrap(),
        format!(
            "bootout\ngui/502/com.gobby.node\nbootstrap\ngui/502\n{}\n",
            service.unit_path.display()
        )
    );
}
