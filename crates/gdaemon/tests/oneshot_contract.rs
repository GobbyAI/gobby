//! What every one-shot subcommand owes before a later leaf fills it.
//!
//! A filled subcommand no longer prints "is not ported yet"; its own test file then holds its
//! contract, and the checks for unfilled ones pass over it.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::process::Output;
use std::time::Duration;

use assert_cmd::Command;
use tempfile::TempDir;

const SUBCOMMANDS: [&str; 10] = [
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
];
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
    for name in SUBCOMMANDS {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name)),
            "{name} is listed in the help: {help}"
        );
        // The parser knows the name, although the help does not list it.
        let own_help = hub.run(&[name, "--help"], None)?;
        assert!(own_help.status.success(), "{name} is not registered");

        let output = hub.run(&[name], None)?;
        let stderr = String::from_utf8(output.stderr)?;
        if !stderr.contains(UNFILLED) {
            // Filled: it may read the hub, so take its connections off the listener.
            while hub.was_contacted()? {}
            continue;
        }
        assert_eq!(output.status.code(), Some(1), "{name}: {stderr}");
        assert!(output.stdout.is_empty(), "{name} wrote to stdout");
        assert!(!hub.was_contacted()?, "{name} opened the hub");
    }
    Ok(())
}

#[test]
fn the_agent_token_marks_a_spawned_caller() -> anyhow::Result<()> {
    let hub = Hub::listening()?;
    for name in SUBCOMMANDS {
        for (token, expected) in [
            (Some(TOKEN_VALUE), "agent token present"),
            (Some("  "), "agent token absent"),
            (None, "agent token absent"),
        ] {
            let output = hub.run(&[name], token)?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            assert!(
                !stderr.contains("unrecognized subcommand"),
                "{name} is not registered"
            );
            assert!(!stdout.contains(TOKEN_VALUE), "{name} printed the token");
            assert!(!stderr.contains(TOKEN_VALUE), "{name} printed the token");
            if stderr.contains(UNFILLED) {
                assert!(stderr.contains(expected), "{name}: {stderr}");
            }
        }
    }
    Ok(())
}
