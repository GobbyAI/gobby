use super::*;
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use tokio::time::timeout;

/// The first spawn's leader exits at once and leaves a group member that finishes its work 0.5 s
/// later, as a pool's cleanup process outlives its parent briefly. A respawn idles until stopped.
const LEADER_EXITS_FIRST: &str = r#"h="$GOBBY_HOME"
if [ -e "$h/first" ]; then exec sleep 60; fi
: > "$h/first"
( sleep 0.5; : > "$h/finished" ) &
exit 1
"#;

/// A leader that exits unexpectedly leaves its group a bounded wait to empty, so a member that
/// exits on its own within it finishes its work instead of being killed.
#[tokio::test]
async fn an_unexpected_exit_lets_the_group_finish_before_it_is_killed() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let command = serde_json::to_string(&["/bin/sh", "-c", LEADER_EXITS_FIRST])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .ok_or_else(|| anyhow::anyhow!("fresh pid file is claimable"))?;
    let mut supervisor = BackendSupervisor::with_lease(None, claim, config);
    let mut state = supervisor.subscribe();
    let (stop, stopping) = watch::channel(false);
    let task = tokio::spawn(async move { supervisor.run(stopping).await });
    // Backoff is published only after the exited group is cleaned up.
    timeout(
        Duration::from_secs(10),
        state.wait_for(|status| matches!(status, BackendStatus::Backoff { .. })),
    )
    .await??;
    stop.send(true)?;
    assert_eq!(
        timeout(Duration::from_secs(10), task).await???,
        SupervisorExit::Stopped
    );
    assert!(
        home.path().join("finished").exists(),
        "the group member was killed before it could finish"
    );
    Ok(())
}
