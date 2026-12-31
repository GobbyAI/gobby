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

    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let service = NodeService::render(
        ServiceBackend::Systemd,
        home.as_path(),
        &home.join(".gobby"),
        OsStr::new("/usr/bin"),
        None,
    )
    .unwrap();
    let commands = home.join("commands");
    let systemctl = home.join("systemctl");
    let loginctl = home.join("loginctl");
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

    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let gobby_home = home.join("Gobby & Tools");
    let service = NodeService::render(
        ServiceBackend::Launchd,
        home.as_path(),
        &gobby_home,
        OsStr::new("/usr/bin"),
        Some(gobby_home.as_os_str()),
    )
    .unwrap();
    let launchctl = home.join("launchctl");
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
        fs::read_to_string(home.join("commands")).unwrap(),
        format!(
            "bootout\ngui/502/com.gobby.node\nbootstrap\ngui/502\n{}\n",
            service.unit_path.display()
        )
    );
}

#[tokio::test]
async fn refuses_a_symlinked_unit_parent_before_writing() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    use super::control::{BackendProgram, ServiceInstallError, install_with};

    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), home.join("Library")).unwrap();
    let service = NodeService::render(
        ServiceBackend::Launchd,
        home.as_path(),
        &home.join(".gobby"),
        OsStr::new("/usr/bin"),
        None,
    )
    .unwrap();
    let error = install_with(
        &service,
        BackendProgram::Launchd {
            launchctl: &home.join("unused-manager"),
            domain: "gui/502",
        },
        Duration::from_secs(3),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ServiceInstallError::Write { .. }));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn failed_manager_command_can_be_retried_with_a_fresh_unit() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::control::{BackendProgram, LingerStatus, ServiceInstallError, install_with};

    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let gobby_home = home.join(".gobby");
    let systemctl = home.join("systemctl");
    fs::write(&systemctl, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();
    let loginctl = home.join("loginctl");
    let manager = || BackendProgram::Systemd {
        systemctl: &systemctl,
        loginctl: &loginctl,
        user: "operator",
        runtime_dir: None,
    };
    let render = |install_path: &str| {
        NodeService::render(
            ServiceBackend::Systemd,
            home.as_path(),
            &gobby_home,
            OsStr::new(install_path),
            None,
        )
        .unwrap()
    };
    let timeout = Duration::from_secs(3);

    let first = render("/first/bin");
    let error = install_with(&first, manager(), timeout).await.unwrap_err();
    assert!(matches!(
        error,
        ServiceInstallError::Command {
            operation: "systemctl --user daemon-reload",
            ..
        }
    ));
    assert_eq!(
        fs::read_to_string(first.unit_path()).unwrap(),
        first.contents()
    );

    fs::write(&systemctl, "#!/bin/sh\nexit 0\n").unwrap();
    let retry = render("/retry/bin");
    let result = install_with(&retry, manager(), timeout).await.unwrap();
    assert_eq!(result, LingerStatus::Unknown);
    assert_eq!(
        fs::read_to_string(retry.unit_path()).unwrap(),
        retry.contents()
    );
}

#[tokio::test]
async fn refuses_a_redirected_launch_agent_log() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    use super::control::{BackendProgram, ServiceInstallError, install_with};

    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let gobby_home = home.join(".gobby");
    let log_dir = gobby_home.join("logs");
    fs::create_dir_all(&log_dir).unwrap();
    let other_file = home.join("other-file");
    fs::write(&other_file, "keep this content").unwrap();
    symlink(&other_file, log_dir.join("node.log")).unwrap();

    let service = NodeService::render(
        ServiceBackend::Launchd,
        &home,
        &gobby_home,
        OsStr::new("/usr/bin"),
        None,
    )
    .unwrap();
    let error = install_with(
        &service,
        BackendProgram::Launchd {
            launchctl: &home.join("unused-manager"),
            domain: "gui/502",
        },
        Duration::from_secs(3),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ServiceInstallError::Write { .. }));
    assert!(!service.unit_path().exists());
    assert_eq!(fs::read_to_string(other_file).unwrap(), "keep this content");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn refuses_an_extended_acl_that_allows_writing_a_unit_ancestor() {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    use std::time::Duration;

    use super::control::{BackendProgram, ServiceInstallError, install_with};

    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let library = home.join("Library");
    fs::create_dir(&library).unwrap();
    assert!(
        Command::new("/bin/chmod")
            .arg("+a")
            .arg("everyone allow add_file,delete_child")
            .arg(&library)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(fs::metadata(&library).unwrap().mode() & 0o022, 0);

    let service = NodeService::render(
        ServiceBackend::Launchd,
        &home,
        &home.join(".gobby"),
        OsStr::new("/usr/bin"),
        None,
    )
    .unwrap();
    let error = install_with(
        &service,
        BackendProgram::Launchd {
            launchctl: &home.join("unused-manager"),
            domain: "gui/502",
        },
        Duration::from_secs(3),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ServiceInstallError::Write { .. }));
    assert!(error.to_string().contains(&*library.to_string_lossy()));
    assert!(!service.unit_path().exists());
}
