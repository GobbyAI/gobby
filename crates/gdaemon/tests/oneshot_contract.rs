//! One-shot commands are registered without appearing in the main help.
//!
//! Requesting a command's help does not contact the hub.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Output;
use std::time::Duration;

use assert_cmd::Command;
use tempfile::TempDir;

#[cfg(unix)]
#[path = "oneshot_contract/managed_services.rs"]
mod managed_services;

const SUBCOMMANDS: [&str; 14] = [
    "project-init",
    "content-sync",
    "handoff-guard",
    "start-proof",
    "status-read",
    "postgres-admin",
    "managed-services",
    "postgres-backup",
    "datastores",
    "hub-backup",
    "pack",
    "unpack",
    "stop-signal",
    "ui",
];

const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";

#[test]
fn memory_backup_requires_a_local_output_before_opening_the_hub() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    let output = hub.run(&["memory-backup"])?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--output"), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(!hub.was_contacted()?);
    Ok(())
}

/// A home whose hub address is a listener that this test owns.
struct Hub {
    home: TempDir,
    listener: TcpListener,
    url: String,
}

impl Hub {
    fn listening() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!(
            "postgresql://gobby_test@{}/gobby_test",
            listener.local_addr()?
        );
        let home = tempfile::tempdir()?;
        std::fs::write(
            home.path().join("bootstrap.yaml"),
            format!("mode: standalone\ndatabase_url: {url}\n"),
        )?;
        Ok(Self {
            home,
            listener,
            url,
        })
    }

    fn run(&self, arguments: &[&str]) -> anyhow::Result<Output> {
        let mut command = Command::cargo_bin("gdaemon")?;
        command
            .args(arguments)
            .env("GOBBY_HOME", self.home.path())
            .env("GOBBY_DATABASE_URL", &self.url)
            .env_remove("GOBBY_AGENT_RUN_ID")
            .env_remove("GOBBY_MANAGED_EXECUTION_ID")
            .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
            .env_remove(AGENT_TOKEN)
            .timeout(Duration::from_secs(30));
        Ok(command.output()?)
    }

    fn was_contacted(&self) -> anyhow::Result<bool> {
        match self.listener.accept() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

#[test]
fn subcommand_help_is_hidden_and_does_not_contact_the_hub() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    let help = String::from_utf8(hub.run(&["--help"])?.stdout)?;
    assert!(help.contains("schema"), "{help}");
    for name in SUBCOMMANDS {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name)),
            "{name} is listed in the help: {help}"
        );
        // The parser knows the name, although the help does not list it.
        let own_help = hub.run(&[name, "--help"])?;
        assert!(own_help.status.success(), "{name} is not registered");
        assert!(!hub.was_contacted()?, "{name} --help opened the hub");
    }
    Ok(())
}

#[test]
fn tasks_backup_rejects_an_invalid_project_before_opening_the_hub() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    let path = hub.home.path().join("tasks.jsonl");
    let output = hub.run(&[
        "tasks-backup",
        "--output",
        path.to_str().expect("UTF-8 fixture path"),
        "--project-id",
        "invalid-project",
    ])?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--project-id"), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(!path.exists());
    assert!(!hub.was_contacted()?);
    Ok(())
}
