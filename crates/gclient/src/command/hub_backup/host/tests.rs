use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use super::{Host, LiveHost, OperatorContext, OperatorOutput};

#[tokio::test]
async fn cancellation_waits_for_the_backup_child_cleanup() -> anyhow::Result<()> {
    let output = interrupt_child("run").await?;
    assert_eq!(output.exit, 130);
    assert!(output.stderr.contains("fixture cleanup complete"));
    Ok(())
}

#[tokio::test]
async fn cancelled_restore_preserves_the_child_exit_and_diagnostic() -> anyhow::Result<()> {
    let output = interrupt_child("restore").await?;
    assert_eq!(output.exit, 17);
    assert!(output.stderr.contains("fixture cleanup complete"));
    Ok(())
}

async fn interrupt_child(action: &str) -> anyhow::Result<OperatorOutput> {
    let temporary = tempfile::tempdir()?;
    let home = temporary.path();
    let context = OperatorContext {
        config_path: None,
        cwd: home.to_owned(),
        gobby_home: home.to_owned(),
        bin_dir: home.to_owned(),
        search_path: None,
        session: None,
        daemon_url: None,
        cargo_target_dir: None,
    };
    let daemon = home.join("gdaemon");
    fs::write(
        &daemon,
        br#"#!/bin/sh
trap 'sleep 0.05; printf "%s\n" cleaned > "$GOBBY_HOME/cleaned"; printf "%s\n" "fixture cleanup complete" >&2; exit 17' TERM
printf '%s\n' ready > "$GOBBY_HOME/ready"
while :; do sleep 0.1; done
"#,
    )?;
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700))?;

    let host = LiveHost::new(&context);
    let mut child = Command::new("gdaemon");
    child.args(["hub-backup", action]);
    let interrupt = async {
        let ready = home.join("ready");
        let mut ticks = tokio::time::interval(Duration::from_millis(20));
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if ready.is_file() {
                    break;
                }
                ticks.tick().await;
            }
        })
        .await;
        host.interrupt.token().cancel();
        ready
    };
    let (output, ready) = tokio::join!(host.one_shot(&mut child), interrupt);
    ready?;
    assert_eq!(
        fs::read_to_string(home.join("cleaned")).ok().as_deref(),
        Some("cleaned\n"),
        "the TERM cleanup must finish before the client returns to restart the daemon",
    );
    Ok(output)
}
