//! `gdaemon hub-backup`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use assert_cmd::Command;
use clap::Parser as _;
use gobby_daemon::oneshot::hub_backup::{Options, run_admitted};

const MARKERS: [&str; 4] = [
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    "GOBBY_AGENT_API_TOKEN",
];
const COPY: &str = "GOBBY_FIXTURE_HUB_BACKUP_ADMISSION";
const UNPROVEN: &str = "spawned_agent_refused: no spawn marker and no readable operator \
                        credential; daemon activation follows the configured owner";

#[derive(clap::Parser)]
struct Line {
    #[command(flatten)]
    options: Options,
}

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    if let Some(action) = std::env::var_os(COPY) {
        let arguments = match action.to_str() {
            Some("run") => vec!["hub-backup", "run"],
            Some("restore") => vec!["hub-backup", "restore", "unused"],
            _ => anyhow::bail!("unexpected admission fixture"),
        };
        let line = Line::try_parse_from(arguments)?;
        std::process::exit(run_admitted(line.options, |_| Some(UNPROVEN)));
    }
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    let docker = root.path().join("docker");
    let contacted = root.path().join("docker-contacted");
    fs::write(&docker, "#!/bin/sh\n: > \"$DOCKER_CONTACT\"\nexit 1\n")?;
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755))?;
    let output = root.path().join("backup");
    let backup = output.to_str().expect("a UTF-8 path");
    let actions: [&[&str]; 2] = [&["run", "--output", backup], &["restore", backup]];

    let (_, module) = module_path!().split_once("::").expect("a test module");
    for action in ["run", "restore"] {
        let result = Command::new(std::env::current_exe()?)
            .args(["--exact", "--nocapture"])
            .arg(format!("{module}::callers_are_admitted_first"))
            .env(COPY, action)
            .env("PATH", root.path())
            .env("DOCKER_CONTACT", &contacted)
            .env("GOBBY_HOME", &home)
            .timeout(Duration::from_secs(10))
            .output()?;
        let stderr = String::from_utf8(result.stderr)?;
        assert_eq!(result.status.code(), Some(1), "{action}: {stderr}");
        assert!(stderr.contains(UNPROVEN), "{action}: {stderr}");
    }

    for action in actions {
        for marker in MARKERS {
            let mut command = Command::cargo_bin("gdaemon")?;
            for name in MARKERS {
                command.env_remove(name);
            }
            let result = command
                .arg("hub-backup")
                .args(action)
                .env(marker, "fixture-marker")
                .env("PATH", root.path())
                .env("DOCKER_CONTACT", &contacted)
                .env("GOBBY_HOME", &home)
                .env("GOBBY_DATABASE_URL", "postgresql://127.0.0.1:9/unused")
                .timeout(Duration::from_secs(10))
                .output()?;
            let stderr = String::from_utf8(result.stderr)?;
            assert_eq!(
                result.status.code(),
                Some(1),
                "{action:?} {marker}: {stderr}"
            );
            assert!(
                stderr.contains("spawned_agent_refused: spawned agents may not stop or start"),
                "{action:?} {marker}: {stderr}"
            );
            assert!(result.stdout.is_empty(), "{action:?} {marker}");
        }
    }
    assert!(!contacted.exists(), "a refused caller reached Docker");
    assert!(!output.exists(), "a refused caller created a backup");
    assert_eq!(
        fs::read_dir(&home)?.count(),
        0,
        "a refused caller wrote files"
    );
    Ok(())
}
