use super::*;
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::worker_ops::WorkerOps;
use tokio::time::timeout;

/// After attachment, the first worker exits and leaves a group member that finishes 0.5 s later.
/// A respawn serves until stopped.
const MARKED_LEADER_EXITS_FIRST: &str = r#"
import asyncio
import os
import subprocess

import recovery_worker as worker

async def exit_with_member(spawn):
    if spawn != 1:
        return
    while not (worker.HOME / "exit-leader").exists():
        await asyncio.sleep(worker.POLL_SECONDS)
    subprocess.Popen(["/bin/sh", "-c", 'sleep 0.5; : > "$1"',
                      "group-member", str(worker.HOME / "finished")])
    first = worker.HOME / "first.tmp"
    first.write_text(str(os.getpid()))
    first.replace(worker.HOME / "first")
    os._exit(1)

worker._exit_on_spawn_marker = exit_with_member
worker.main()
"#;

fn exiting_worker_config(home: &Path) -> anyhow::Result<BackendConfig> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = crate_dir.join("../..");
    std::fs::write(
        home.join("fixture.json"),
        r#"{"exit_on_spawn_marker":true}"#,
    )?;
    let command = serde_json::json!([
        root.join(".venv/bin/python"),
        "-c",
        MARKED_LEADER_EXITS_FIRST
    ]);
    let mut config = BackendConfig::from_command_json(home, Some(&command.to_string()))?;
    config.environment.insert(
        "PYTHONPATH".into(),
        std::env::join_paths([crate_dir.join("tests/fixtures"), root.join("src")])?,
    );
    config
        .environment
        .insert("GOBBY_TEST_PROTECT".into(), "1".into());
    Ok(config)
}

async fn release_attached_leader(home: &Path, worker: &WorkerOps) -> anyhow::Result<()> {
    timeout(Duration::from_secs(60), async {
        while worker.current().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for the marked group-exit worker to attach")?;
    std::fs::write(home.join("exit-leader"), "")?;
    Ok(())
}

/// Whether `pid` still names a process, a zombie included: only ESRCH means it is gone.
fn pid_allocated(pid: i32) -> bool {
    // SAFETY: signal 0 performs only the existence and permission check; nothing is delivered.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The exited leader stays unreaped while its group still has a member, so its pid, which is the
/// group id the supervisor later signals, cannot be handed to an unrelated process group.
#[tokio::test]
async fn an_exited_leader_keeps_its_group_id_while_a_member_lives() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config = exiting_worker_config(home.path())?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .ok_or_else(|| anyhow::anyhow!("fresh pid file is claimable"))?;
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
    let worker = supervisor.worker_ops();
    let mut state = supervisor.subscribe();
    let (stop, stopping) = watch::channel(false);
    let task = tokio::spawn(async move { supervisor.run(stopping).await });
    release_attached_leader(home.path(), &worker).await?;
    let first = home.path().join("first");
    let leader: i32 = timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&first) {
                break text.trim().parse();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    // The leader exits right after writing its pid; the member lives 0.5 s more.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let member_alive = !home.path().join("finished").exists();
    let held = pid_allocated(leader);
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
        member_alive,
        "the member finished before the check, so it proves nothing"
    );
    assert!(
        held,
        "the exited leader {leader} was reaped while its group still had a member"
    );
    Ok(())
}

/// The leader exits at once and leaves a group member that marks its survival 2 s later, past
/// the group wait, unless it is killed first.
const LEADER_LEAVES_A_MEMBER: &str = r#"h="$GOBBY_HOME"
( sleep 2; : > "$h/survived" ) &
: > "$h/started"
exit 0
"#;

/// The leader idles until it is killed; a group member finishes its work 0.5 s after it starts.
const LEADER_LIVES_WITH_A_FINISHING_MEMBER: &str = r#"h="$GOBBY_HOME"
( sleep 0.5; : > "$h/finished" ) &
: > "$h/started"
exec sleep 60
"#;

async fn wait_for_file(path: &std::path::Path) -> anyhow::Result<String> {
    Ok(timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                break text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?)
}

/// Once the leader is reaped, its group ID no longer belongs to the backend, so ending the group
/// neither probes nor signals it, and the backend keeps no group to signal later.
#[tokio::test]
async fn a_reaped_leader_s_group_is_left_alone() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let command = serde_json::to_string(&["/bin/sh", "-c", LEADER_LEAVES_A_MEMBER])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let mut backend = BackendChild::spawn(&config, None).await?;
    wait_for_file(&home.path().join("started")).await?;
    timeout(Duration::from_secs(10), backend.child.wait()).await??;
    let ended = group_exit::end_group_then_reap(
        &mut backend.child,
        &mut backend.group,
        group_exit::GROUP_EXIT_WAIT,
    );
    timeout(Duration::from_secs(10), ended).await??;
    assert!(
        backend.group.is_none(),
        "the backend still holds the group ID"
    );
    let survived = timeout(
        Duration::from_secs(5),
        wait_for_file(&home.path().join("survived")),
    )
    .await;
    assert!(
        survived.is_ok(),
        "the group of a reaped leader was signalled"
    );
    Ok(())
}

/// Dropping a backend whose leader still runs gives the rest of its group the bounded wait, so a
/// member that exits on its own within it finishes its work instead of being killed.
#[tokio::test]
async fn a_dropped_backend_lets_its_group_finish_before_it_is_killed() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let command = serde_json::to_string(&["/bin/sh", "-c", LEADER_LIVES_WITH_A_FINISHING_MEMBER])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let backend = BackendChild::spawn(&config, None).await?;
    wait_for_file(&home.path().join("started")).await?;
    drop(backend);
    assert!(
        home.path().join("finished").exists(),
        "dropping the backend killed the group member before it could finish"
    );
    Ok(())
}

/// The leader idles until it is killed; a group member never exits on its own.
const LEADER_LIVES_WITH_A_LINGERING_MEMBER: &str = r#"h="$GOBBY_HOME"
sleep 60 &
printf %s "$!" > "$h/member.tmp" && mv "$h/member.tmp" "$h/member"
exec sleep 60
"#;

/// Dropping a backend whose group never empties returns within the bounded wait, counted from
/// the start of the cleanup, and kills the member that outlived it.
#[tokio::test]
async fn a_dropped_backend_s_lingering_group_is_killed_within_the_wait() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let command = serde_json::to_string(&["/bin/sh", "-c", LEADER_LIVES_WITH_A_LINGERING_MEMBER])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let backend = BackendChild::spawn(&config, None).await?;
    let member: i32 = wait_for_file(&home.path().join("member"))
        .await?
        .trim()
        .parse()?;
    let started = std::time::Instant::now();
    drop(backend);
    let took = started.elapsed();
    assert!(
        took < group_exit::GROUP_EXIT_WAIT + Duration::from_millis(500),
        "dropping the backend took {took:?}"
    );
    let gone = timeout(Duration::from_secs(5), async {
        while pid_allocated(member) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(gone.is_ok(), "the lingering member {member} was not killed");
    Ok(())
}

/// A leader that exits unexpectedly leaves its group a bounded wait to empty, so a member that
/// exits on its own within it finishes its work instead of being killed.
#[tokio::test]
async fn an_unexpected_exit_lets_the_group_finish_before_it_is_killed() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config = exiting_worker_config(home.path())?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .ok_or_else(|| anyhow::anyhow!("fresh pid file is claimable"))?;
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
    let worker = supervisor.worker_ops();
    let mut state = supervisor.subscribe();
    let (stop, stopping) = watch::channel(false);
    let task = tokio::spawn(async move { supervisor.run(stopping).await });
    release_attached_leader(home.path(), &worker).await?;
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
