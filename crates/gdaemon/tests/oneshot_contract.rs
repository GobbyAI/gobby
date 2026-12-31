//! What every one-shot subcommand owes before a later leaf fills it.
//!
//! Every subcommand is asked for its help. Only one whose source still answers through
//! `not_ported` is executed: a filled one can change the machine, so its own test file runs it
//! in isolation. A leaf that fills a slot needs no change here.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Output;
use std::time::Duration;

use assert_cmd::Command;
use tempfile::TempDir;

/// Each subcommand and the source of its module.
const SUBCOMMANDS: [(&str, &str); 14] = [
    (
        "project-init",
        include_str!("../src/oneshot/project_init.rs"),
    ),
    (
        "content-sync",
        include_str!("../src/oneshot/content_sync.rs"),
    ),
    (
        "handoff-guard",
        include_str!("../src/oneshot/handoff_guard.rs"),
    ),
    ("start-proof", include_str!("../src/oneshot/start_proof.rs")),
    ("status-read", include_str!("../src/oneshot/status_read.rs")),
    (
        "postgres-admin",
        include_str!("../src/oneshot/postgres_admin.rs"),
    ),
    (
        "managed-services",
        include_str!("../src/oneshot/managed_services.rs"),
    ),
    (
        "postgres-backup",
        include_str!("../src/oneshot/postgres_backup.rs"),
    ),
    ("datastores", include_str!("../src/oneshot/datastores.rs")),
    ("hub-backup", include_str!("../src/oneshot/hub_backup.rs")),
    ("pack", include_str!("../src/oneshot/pack.rs")),
    ("unpack", include_str!("../src/oneshot/pack.rs")),
    ("stop-signal", include_str!("../src/oneshot/stop_signal.rs")),
    ("ui", include_str!("../src/oneshot/ui.rs")),
];

/// The subcommands that are safe to execute here, chosen before any process starts.
fn unfilled() -> impl Iterator<Item = &'static str> {
    SUBCOMMANDS
        .into_iter()
        .filter(|(name, source)| source.contains(&format!("not_ported(\"{name}\", caller)")))
        .map(|(name, _)| name)
}

const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
const TOKEN_VALUE: &str = "do-not-print-this-agent-token";
const UNFILLED: &str = "is not ported yet";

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

    fn run(&self, arguments: &[&str], agent_token: Option<&str>) -> anyhow::Result<Output> {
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
        if let Some(token) = agent_token {
            command.env(AGENT_TOKEN, token);
        }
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
fn unfilled_subcommands_refuse_without_a_hub() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    let help = String::from_utf8(hub.run(&["--help"], None)?.stdout)?;
    assert!(help.contains("schema"), "{help}");
    for (name, _) in SUBCOMMANDS {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name)),
            "{name} is listed in the help: {help}"
        );
        // The parser knows the name, although the help does not list it.
        let own_help = hub.run(&[name, "--help"], None)?;
        assert!(own_help.status.success(), "{name} is not registered");
        assert!(!hub.was_contacted()?, "{name} --help opened the hub");
    }
    for name in unfilled() {
        let output = hub.run(&[name], None)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stderr.contains(UNFILLED), "{name}: {stderr}");
        assert_eq!(output.status.code(), Some(1), "{name}: {stderr}");
        assert!(output.stdout.is_empty(), "{name} wrote to stdout");
        assert!(!hub.was_contacted()?, "{name} opened the hub");
    }
    Ok(())
}

#[test]
fn tasks_backup_rejects_an_invalid_project_before_opening_the_hub() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    let path = hub.home.path().join("tasks.jsonl");
    let output = hub.run(
        &[
            "tasks-backup",
            "--output",
            path.to_str().expect("UTF-8 fixture path"),
            "--project-id",
            "invalid-project",
        ],
        None,
    )?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--project-id"), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(!path.exists());
    assert!(!hub.was_contacted()?);
    Ok(())
}

#[test]
fn the_agent_token_marks_a_spawned_caller() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    for name in unfilled() {
        for (token, expected) in [
            (Some(TOKEN_VALUE), "agent token present"),
            (Some("  "), "agent token absent"),
            (None, "agent token absent"),
        ] {
            let output = hub.run(&[name], token)?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            assert!(!stdout.contains(TOKEN_VALUE), "{name} printed the token");
            assert!(!stderr.contains(TOKEN_VALUE), "{name} printed the token");
            assert!(stderr.contains(UNFILLED), "{name}: {stderr}");
            assert!(stderr.contains(expected), "{name}: {stderr}");
        }
    }
    Ok(())
}
