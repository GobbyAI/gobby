#![cfg(unix)]

#[path = "node_support/checkout_tests.rs"]
mod checkout_tests;
use super::node_support::fake_gterm;
#[cfg(target_os = "macos")]
#[path = "node_support/fd_constructor_tests.rs"]
mod fd_constructor_tests;
#[path = "node_support/fd_hygiene.rs"]
mod fd_hygiene;
#[path = "node_support/launch_tests.rs"]
mod launch_tests;
#[path = "node_support/report_tests.rs"]
mod report_tests;
#[path = "node_support/runtime_regressions.rs"]
mod runtime_regressions;
#[path = "node_support/workspace_fixtures.rs"]
mod workspace_fixtures;

use anyhow::{Context, Result};
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_daemon::node_commands::{
    ExitReason, ReportExit, SandboxBackend, SpawnMode, SpawnWorkspace, WorkspaceMode,
};
use gobby_daemon::nodes::agents::{
    NodeAgents,
    removal_lock::RemovalLock,
    repair::{self, RepairEnv},
    sandbox::{
        PolicyInputs, checkout_component, gcode_runtime_digest, resolve_srt_policy,
        runtime::{
            SRT_VERSION, SrtInstallation, prepare_launch, prepare_launch_with, verify_srt_content,
        },
    },
    state::{AgentState, ExitRecord, RunPhase, RunRecord, WorkspaceRecord},
    workspace,
};
use gobby_daemon::state::NodeServices;
use gobby_terminals::control::{ControlError, SpawnPrepared};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixStream;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use workspace_fixtures::{
    FIXTURE_HOME, FIXTURE_HOOKS_DIR, PROJECT_ID, clone_of, fake_uv, git, golden_path,
    is_git_ignored, pending_recovery, source_repo,
};

#[tokio::test]
async fn host_epoch_counter_follows_epoch() -> Result<()> {
    use gobby_daemon::nodes::agents::host::NodeEpochAuthority;
    use gobby_terminals::host::EpochAuthority;
    let home = tempfile::tempdir()?;
    let agents = std::sync::Arc::new(NodeAgents::open(home.path())?);
    let authority = NodeEpochAuthority {
        agents: agents.clone(),
    };
    let machine = uuid::Uuid::new_v4();
    authority.observe_epoch(machine, "epoch-one").await?;
    authority.observe_epoch(machine, "epoch-one").await?;
    assert_eq!(agents.state.lock().await.host_epoch, 1);
    let reopened = NodeAgents::open(home.path())?;
    assert_eq!(
        reopened.state.lock().await.host_epoch_id.as_deref(),
        Some("epoch-one")
    );
    authority.observe_epoch(machine, "epoch-two").await?;
    assert_eq!(agents.state.lock().await.host_epoch, 2);
    let disk: AgentState =
        serde_json::from_slice(&fs::read(home.path().join("node/agents.json"))?)?;
    assert_eq!(disk.host_epoch, 2);
    assert_eq!(disk.host_epoch_id.as_deref(), Some("epoch-two"));
    assert!(authority.bindings("epoch-two").await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn host_control_reconnects() -> Result<()> {
    let home = tempfile::tempdir()?;
    let host = fake_gterm::FakeGterm::start(home.path()).await?;
    let agents = NodeAgents::open(home.path())?;
    let first = agents.host.call(|client| Box::pin(client.list())).await?;
    assert_eq!(first.epoch, fake_gterm::EPOCH);
    host.drop_next_list();
    let second = agents.host.call(|client| Box::pin(client.list())).await?;
    assert_eq!(second.epoch, fake_gterm::EPOCH);
    let requests = host.requests();
    assert_eq!(
        requests.iter().filter(|r| r["method"] == "hello").count(),
        2
    );
    assert_eq!(requests.iter().filter(|r| r["method"] == "list").count(), 3);
    assert!(
        requests
            .iter()
            .filter(|r| r["method"] == "hello")
            .all(|r| r["control_token"] == fake_gterm::TOKEN)
    );
    Ok(())
}

#[tokio::test]
async fn node_adopts_terminal_host() -> Result<()> {
    use std::{net::TcpListener, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let home = tempfile::tempdir()?;
    let mut host = fake_gterm::FakeGterm::start(home.path()).await?;
    let first = TcpListener::bind("127.0.0.1:0")?;
    let second = TcpListener::bind("127.0.0.1:0")?;
    let port = first.local_addr()?.port();
    gobby_core::durable_file::durable_replace(
        &home.path().join("bootstrap.yaml"),
        format!(
            "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\napi_key: node-test-key\n\
         daemon_port: {port}\nwebsocket_port: {}\nbind_host: 127.0.0.1\n",
            second.local_addr()?.port()
        )
        .as_bytes(),
        0o600,
    )?;
    fs::write(
        home.path().join("machine_id"),
        uuid::Uuid::new_v4().to_string(),
    )?;
    drop((first, second));
    let log = home.path().join("serve.log");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .kill_on_drop(true)
        .arg("serve")
        .env("GOBBY_HOME", home.path())
        .env_remove("GOBBY_PARENT_FD")
        .env_remove("GOBBY_SERVICE_LAUNCH")
        .env_remove("GOBBY_SERVICE_NONCE")
        .stderr(fs::File::create(&log)?)
        .spawn()?;
    let mut stream = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            anyhow::ensure!(
                child.try_wait()?.is_none(),
                "node exited: {}",
                fs::read_to_string(&log)?
            );
            if let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                return Ok::<_, anyhow::Error>(stream);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    // A bound socket alone precedes serve_doors; health answers only once its accept loops
    // run, and the SIGTERM handler is registered before they start.
    stream
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await??;
    assert!(
        response.starts_with(b"HTTP/1.1 503"),
        "unavailable fake hub must return HTTP 503"
    );
    let requests = host.requests();
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "hello" && r["control_token"] == fake_gterm::TOKEN),
        "node must authenticate to the adopted host; requests={requests:?}"
    );
    let state: AgentState =
        serde_json::from_slice(&fs::read(home.path().join("node/agents.json"))?)?;
    assert_eq!(state.host_epoch_id.as_deref(), Some(fake_gterm::EPOCH));
    // Graceful daemon shutdown must preserve the separately owned terminal host.
    // SAFETY: this is our live child, retained until wait reaps it below.
    assert_eq!(
        unsafe { libc::kill(child.id().expect("node PID") as i32, libc::SIGTERM) },
        0
    );
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await??;
    assert!(
        status.success(),
        "graceful node shutdown: {status}; {}",
        fs::read_to_string(&log)?
    );
    assert!(host.alive()?);
    Ok(())
}

#[tokio::test]
async fn fake_host_emits_terminal_exit() -> Result<()> {
    use gobby_terminals::control::{ControlClient, HostEventKind};
    let home = tempfile::tempdir()?;
    let host = fake_gterm::FakeGterm::start(home.path()).await?;
    let stream = tokio::net::UnixStream::connect(home.path().join("gterm-control.sock")).await?;
    let mut client = ControlClient::new(stream);
    client.hello(fake_gterm::TOKEN).await?;
    client.subscribe_events(None).await?;
    host.terminal_exited()?;
    let event =
        tokio::time::timeout(std::time::Duration::from_secs(2), client.next_event()).await??;
    assert!(matches!(event.kind, HostEventKind::TerminalExited { .. }));
    Ok(())
}

#[tokio::test]
async fn host_control_rejects_wrong_token_without_replay() -> Result<()> {
    use gobby_terminals::control::ControlError;
    let home = tempfile::tempdir()?;
    let host = fake_gterm::FakeGterm::start(home.path()).await?;
    fs::write(home.path().join("gterm-control.token"), "wrong-token\n")?;
    let agents = NodeAgents::open(home.path())?;
    let result = agents.host.call(|client| Box::pin(client.list())).await;
    assert!(matches!(result, Err(ControlError::Host { error, .. }) if error == "token_mismatch"));
    let requests = host.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "hello");
    Ok(())
}

#[tokio::test]
async fn host_epoch_commit_failure_does_not_publish_generation() -> Result<()> {
    use gobby_daemon::nodes::agents::host::NodeEpochAuthority;
    use gobby_terminals::host::EpochAuthority;
    let home = tempfile::tempdir()?;
    let agents = std::sync::Arc::new(NodeAgents::open(home.path())?);
    let authority = NodeEpochAuthority {
        agents: agents.clone(),
    };
    let machine = uuid::Uuid::new_v4();
    authority.observe_epoch(machine, "old").await?;
    let saved = agents.state.lock().await.clone();
    fs::rename(home.path().join("node"), home.path().join("saved-node"))?;
    fs::write(home.path().join("node"), b"not a directory")?;
    assert!(authority.observe_epoch(machine, "new").await.is_err());
    assert_eq!(*agents.state.lock().await, saved);
    fs::remove_file(home.path().join("node"))?;
    fs::rename(home.path().join("saved-node"), home.path().join("node"))?;
    authority.observe_epoch(machine, "new").await?;
    assert_eq!(agents.state.lock().await.host_epoch, 2);
    Ok(())
}

#[tokio::test]
async fn stand_in_rejects_spawn_without_reservation() -> Result<()> {
    let result = stand_in_spawn_with_reservation(None, None).await?;
    assert!(
        matches!(&result, Err(ControlError::Host { error, .. }) if error == "invalid_reservation"),
        "expected invalid_reservation, got {result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn stand_in_rejects_spawn_with_nonmatching_reservation() -> Result<()> {
    let result =
        stand_in_spawn_with_reservation(Some("unassigned-fixture-id"), Some("fixture-key")).await?;
    assert!(
        matches!(&result, Err(ControlError::Host { error, .. }) if error == "invalid_reservation"),
        "expected invalid_reservation, got {result:?}"
    );
    Ok(())
}

async fn stand_in_spawn_with_reservation(
    reservation_id: Option<&str>,
    reserve_key: Option<&str>,
) -> Result<Result<SpawnPrepared, ControlError>> {
    use gobby_terminals::control::{ControlClient, SpawnRequest};

    let home = tempfile::tempdir()?;
    let _host = fake_gterm::FakeGterm::start(home.path()).await?;
    let stream = tokio::net::UnixStream::connect(home.path().join("gterm-control.sock")).await?;
    let mut client = ControlClient::new(stream);
    client.hello(fake_gterm::TOKEN).await?;
    Ok(client
        .spawn(&SpawnRequest {
            terminal_id: "reservation-fixture".into(),
            spawn_key: "unreserved-attempt".into(),
            argv: vec!["fake-provider".into()],
            cwd: home.path().display().to_string(),
            env: Default::default(),
            clear_env: false,
            cols: 80,
            rows: 24,
            commit_deadline_ms: 10_000,
            reservation_id: reservation_id.map(str::to_owned),
            reserve_key: reserve_key.map(str::to_owned),
        })
        .await)
}

#[tokio::test]
async fn fake_host_scripts_inventory_and_spawn_lifecycle() -> Result<()> {
    use gobby_terminals::control::{ControlClient, SpawnRequest, WriteKind, WriteRequest};
    use serde_json::json;
    let home = tempfile::tempdir()?;
    let inventory = vec![json!({"terminal_id":"existing", "host_terminal_id":"existing-host"})];
    let host = fake_gterm::FakeGterm::start_with_inventory(home.path(), inventory.clone()).await?;
    let stream = tokio::net::UnixStream::connect(home.path().join("gterm-control.sock")).await?;
    let mut client = ControlClient::new(stream);
    client.hello(fake_gterm::TOKEN).await?;
    assert_eq!(client.list().await?.terminals, inventory);
    let mut request = SpawnRequest {
        terminal_id: "new".into(),
        spawn_key: "stable-key".into(),
        argv: vec!["fake-provider".into()],
        cwd: home.path().display().to_string(),
        env: Default::default(),
        clear_env: false,
        cols: 80,
        rows: 24,
        commit_deadline_ms: 10_000,
        reservation_id: None,
        reserve_key: None,
    };
    let reserved = client.reserve_observer("new", "stable-key").await?;
    request.reservation_id = reserved["reservation_id"].as_str().map(str::to_owned);
    request.reserve_key = Some("stable-key".into());
    let prepared = client.spawn(&request).await?;
    assert_eq!(prepared.terminal_id, "new");
    assert_eq!(prepared.spawn_key, "stable-key");
    assert_eq!(
        client.list().await?.terminals.len(),
        1,
        "prepare is not committed"
    );
    client
        .spawn_commit(&prepared.terminal_id, &prepared.spawn_key, None)
        .await?;
    let listed = client.list().await?;
    assert_eq!(listed.terminals.len(), 2);
    assert!(
        listed
            .terminals
            .iter()
            .any(|item| item["host_terminal_id"] == prepared.host_terminal_id)
    );
    client
        .write(&WriteRequest {
            host_terminal_id: prepared.host_terminal_id.clone(),
            kind: WriteKind::Input,
            data: b"hello".to_vec(),
            submit: Some(true),
        })
        .await?;
    client.kill(&prepared.host_terminal_id, 0).await?;
    assert_eq!(client.list().await?.terminals, inventory);
    let reserved = client.reserve_observer("aborted", "abort-key").await?;
    let aborted = client
        .spawn(&SpawnRequest {
            terminal_id: "aborted".into(),
            spawn_key: "abort-key".into(),
            reservation_id: reserved["reservation_id"].as_str().map(str::to_owned),
            reserve_key: Some("abort-key".into()),
            ..request
        })
        .await?;
    client.kill(&aborted.host_terminal_id, 0).await?;
    assert_eq!(client.list().await?.terminals, inventory);
    let requests = host.requests();
    for method in ["hello", "list", "spawn", "spawn_commit", "write", "kill"] {
        assert!(
            requests.iter().any(|r| r["method"] == method),
            "missing {method}"
        );
    }
    Ok(())
}

fn workspace(root: &Path, reused: bool) -> WorkspaceRecord {
    WorkspaceRecord {
        mode: WorkspaceMode::Worktree,
        path: root.join("workspace"),
        branch_name: "agent/run".into(),
        base_branch: Some("main".into()),
        source_root: root.join("source"),
        reused,
        created: !reused,
        #[cfg(unix)]
        removal_witness: None,
        #[cfg(unix)]
        stale_removal: None,
    }
}

#[cfg(unix)]
fn created_workspace(mut record: WorkspaceRecord) -> Result<WorkspaceRecord> {
    use gobby_core::checkout_admission::{Kind, removal::Witness};

    let kind = match record.mode {
        WorkspaceMode::Worktree => Kind::Worktree,
        WorkspaceMode::Clone => Kind::Clone,
    };
    record.removal_witness = Some(Witness::observe(
        kind,
        &record.path,
        &record.source_root,
        Some(&record.branch_name),
        record.base_branch.as_deref(),
    )?);
    record.created = true;
    Ok(record)
}

fn run(phase: RunPhase, workspace: Option<WorkspaceRecord>) -> RunRecord {
    RunRecord {
        terminal_id: "terminal".into(),
        phase,
        accepted_at_ms: 100,
        workspace,
        host_terminal_id: Some("host-terminal".into()),
        prompt_exit_pending: false,
    }
}

fn exit(run_id: &str, ended_at_ms: u64) -> ExitRecord {
    ExitRecord {
        exit: ReportExit {
            run_id: run_id.into(),
            terminal_id: "finished-terminal".into(),
            launched: true,
            exit_code: Some(0),
            reason: ExitReason::Exited,
            workspace: None,
            sandbox: None,
        },
        ended_at_ms,
    }
}

#[tokio::test]
async fn agent_state_round_trips() -> Result<()> {
    let home = tempfile::tempdir()?;
    let agents = NodeAgents::open(home.path())?;
    let path = home.path().join("node/agents.json");
    assert!(path.is_file(), "opening absent state must persist it");
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), agents.changed.notified())
            .await
            .is_ok(),
        "initial commit must notify consumers"
    );
    assert_eq!(
        fs::metadata(path.parent().unwrap())?.permissions().mode() & 0o777,
        0o700
    );
    let old_file = fs::File::open(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    let expected = {
        let mut state = agents.state.lock().await;
        state.hub_epoch = Some(7);
        state.host_epoch = 3;
        state.host_epoch_id = Some("host-epoch".into());
        state.runs.insert(
            "live".into(),
            run(RunPhase::Launched, Some(workspace(home.path(), false))),
        );
        state
            .removals
            .insert("old".into(), workspace(home.path(), false));
        state.cancelled.insert("cancelled".into(), 123);
        state.exits.push(exit("finished", 200));
        assert_eq!(state.live_and_accepted(), 1);
        state.commit(&agents.home, &agents.changed)?;
        state.clone()
    };
    assert_ne!(
        old_file.metadata()?.ino(),
        fs::metadata(&path)?.ino(),
        "commit must replace by rename"
    );
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert!(!home.path().join("node/agents.json.tmp").exists());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), agents.changed.notified())
            .await
            .is_ok()
    );
    drop(agents);
    let reopened = NodeAgents::open(home.path())?;
    assert_eq!(*reopened.state.lock().await, expected);
    Ok(())
}

#[tokio::test]
async fn revision_never_repeats_after_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut previous = 0;
    for _ in 0..4 {
        let agents = NodeAgents::open(home.path())?;
        let mut state = agents.state.lock().await;
        let revision = state.next_revision(&agents.home, &agents.changed)?;
        assert!(revision > previous, "revision must survive every reopen");
        let persisted: AgentState =
            serde_json::from_slice(&fs::read(home.path().join("node/agents.json"))?)?;
        assert_eq!(
            persisted.revision, revision,
            "value must be durable before return"
        );
        previous = revision;
    }
    Ok(())
}

#[test]
fn prepare_refuses_unreadable_agent_state() -> Result<()> {
    let home = tempfile::tempdir()?;
    let state_path = home.path().join("node/agents.json");
    fs::create_dir(state_path.parent().unwrap())?;
    fs::write(&state_path, b"{broken")?;
    let bootstrap = parse_hub_database_bootstrap(
        "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\napi_key: gobby_00000000000000000000000000000000000000000002CZclj\n",
    )?.expect("node bootstrap");
    let prepared =
        NodeServices::prepare(&bootstrap, &home.path().join("bootstrap.yaml"), home.path());
    assert!(prepared.is_err(), "corrupt state must prevent node startup");
    let message = format!("{:#}", prepared.err().unwrap());
    assert!(
        message.contains(&state_path.display().to_string()),
        "{message}"
    );
    assert!(message.contains("move it aside to reset"), "{message}");
    assert_eq!(fs::read(&state_path)?, b"{broken");
    Ok(())
}

#[tokio::test]
async fn cancel_records_survive_restart_and_expire() -> Result<()> {
    let home = tempfile::tempdir()?;
    let now = 2 * 24 * 60 * 60 * 1_000;
    let cutoff = now - 24 * 60 * 60 * 1_000;
    {
        let agents = NodeAgents::open(home.path())?;
        let mut state = agents.state.lock().await;
        state.cancelled.insert("expired".into(), cutoff - 1);
        state.cancelled.insert("boundary".into(), cutoff);
        state.cancelled.insert("recent".into(), now);
        state.cancelled.insert("future".into(), now + 1);
        state.commit(&agents.home, &agents.changed)?;
    }
    let agents = NodeAgents::open(home.path())?;
    {
        let mut state = agents.state.lock().await;
        assert_eq!(
            state.cancelled.len(),
            4,
            "open must retain cancellation records"
        );
        state.prune_cancelled(now);
        assert!(!state.cancelled.contains_key("expired"));
        assert!(state.cancelled.contains_key("boundary"));
        assert!(state.cancelled.contains_key("recent"));
        assert!(state.cancelled.contains_key("future"));
        state.commit(&agents.home, &agents.changed)?;
    }
    let reopened = NodeAgents::open(home.path())?;
    assert_eq!(reopened.state.lock().await.cancelled.len(), 3);
    Ok(())
}

#[tokio::test]
async fn restart_fails_unlaunched_runs() -> Result<()> {
    let home = tempfile::tempdir()?;
    {
        let agents = NodeAgents::open(home.path())?;
        let mut state = agents.state.lock().await;
        state.exits.push(exit("previous", 1));
        state
            .removals
            .insert("existing-removal".into(), workspace(home.path(), false));
        state
            .runs
            .insert("accepted".into(), run(RunPhase::Accepted, None));
        state.runs.insert(
            "preparing".into(),
            run(RunPhase::Preparing, Some(workspace(home.path(), false))),
        );
        state.runs.insert(
            "reused".into(),
            run(RunPhase::Preparing, Some(workspace(home.path(), true))),
        );
        state.runs.insert(
            "launched".into(),
            run(RunPhase::Launched, Some(workspace(home.path(), false))),
        );
        assert_eq!(state.live_and_accepted(), 4);
        state.commit(&agents.home, &agents.changed)?;
    }
    let recovered = {
        let agents = NodeAgents::open(home.path())?;
        let state = agents.state.lock().await;
        assert_eq!(state.live_and_accepted(), 1);
        assert!(state.runs.contains_key("launched"));
        assert_eq!(state.removals.len(), 1);
        assert!(state.removals.contains_key("existing-removal"));
        assert!(!state.removals.contains_key("preparing"));
        assert!(!state.removals.contains_key("reused"));
        assert_eq!(state.exits.len(), 4);
        assert_eq!(state.exits[0].exit.run_id, "previous");
        assert!(
            state
                .exits
                .windows(2)
                .all(|pair| pair[0].ended_at_ms <= pair[1].ended_at_ms)
        );
        for recovered in &state.exits[1..] {
            assert_eq!(recovered.exit.reason, ExitReason::PrepareFailed);
            assert!(!recovered.exit.launched);
            assert!(
                recovered.exit.workspace.is_none(),
                "a launched:false exit names no workspace"
            );
            assert!(recovered.exit.exit_code.is_none());
        }
        state.clone()
    };
    let reopened = NodeAgents::open(home.path())?;
    assert_eq!(
        *reopened.state.lock().await,
        recovered,
        "recovery must persist and be idempotent"
    );
    Ok(())
}

fn never() -> bool {
    false
}

fn always() -> bool {
    true
}

fn repair_env<'a>(home: &'a Path, hooks_dir: &'a Path, claude_json: &'a Path) -> RepairEnv<'a> {
    RepairEnv {
        home,
        hooks_dir,
        claude_json,
        uv: None,
        seed_timeout: Duration::from_secs(180),
    }
}

/// Gobby home with a canonical spelling, so record paths match what git reports.
fn canonical_home(root: &Path) -> Result<PathBuf> {
    let home = root.join("home");
    fs::create_dir_all(&home)?;
    Ok(fs::canonicalize(home)?)
}

fn worktree_spawn(branch: &str) -> SpawnWorkspace {
    SpawnWorkspace {
        mode: SpawnMode::Worktree,
        path: None,
        branch_name: Some(branch.into()),
        base_branch: None,
    }
}

fn clone_spawn(branch: &str) -> SpawnWorkspace {
    SpawnWorkspace {
        mode: SpawnMode::Clone,
        path: None,
        branch_name: Some(branch.into()),
        base_branch: None,
    }
}

fn existing_spawn(path: &Path, branch: &str) -> SpawnWorkspace {
    SpawnWorkspace {
        mode: SpawnMode::Existing,
        path: Some(path.display().to_string()),
        branch_name: Some(branch.into()),
        base_branch: None,
    }
}

async fn accept_run(agents: &NodeAgents, run_id: &str) -> Result<()> {
    let mut state = agents.state.lock().await;
    state
        .runs
        .insert(run_id.into(), run(RunPhase::Accepted, None));
    state.commit(&agents.home, &agents.changed)?;
    Ok(())
}

fn persisted_state(home: &Path) -> Result<AgentState> {
    Ok(serde_json::from_slice(&fs::read(
        home.join("node/agents.json"),
    )?)?)
}

/// The `[sync]` block of a fake `uv` log, or empty when `sync` never ran.
fn sync_block(log: &Path) -> String {
    fs::read_to_string(log)
        .unwrap_or_default()
        .split("argv: ")
        .find(|block| block.starts_with("[sync]"))
        .unwrap_or_default()
        .to_owned()
}

fn add_worktree(source: &Path, record: &WorkspaceRecord) -> Result<()> {
    let path = record.path.display().to_string();
    fs::create_dir_all(record.path.parent().expect("workspace has a parent"))?;
    git(
        source,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            record.branch_name.as_str(),
            path.as_str(),
            "main",
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn worktree_prepared_with_record_first() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    let planned = workspace::plan_workspace(
        "run-1",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/feature"),
        &home,
    )?
    .expect("worktree mode plans a record");
    assert_eq!(
        planned.path,
        home.join("worktrees").join(PROJECT_ID).join("run-1")
    );
    assert_eq!(planned.branch_name, "agent/feature-run-1");
    assert_eq!(planned.base_branch.as_deref(), Some("main"));
    assert!(!planned.reused);

    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-1").await?;

    // A missing base makes `git worktree add` fail; the record must already be on disk.
    let broken = WorkspaceRecord {
        base_branch: Some("no-such-base".into()),
        ..planned.clone()
    };
    workspace::prepare(&agents, "run-1", &broken, "codex", &env, &never)
        .await
        .expect_err("a missing base must fail preparation");
    let persisted = persisted_state(&home)?;
    let on_disk = persisted.runs.get("run-1").expect("run is persisted");
    assert_eq!(on_disk.phase, RunPhase::Preparing);
    assert_eq!(on_disk.workspace.as_ref(), Some(&broken));
    assert!(!broken.path.exists(), "no worktree exists when git fails");

    workspace::prepare(&agents, "run-1", &planned, "codex", &env, &never).await?;
    assert!(planned.path.join("README.md").is_file());
    let worktrees = git(&source, &["worktree", "list", "--porcelain"])?;
    assert!(worktrees.contains(&planned.path.display().to_string()));
    assert!(
        !git(&source, &["branch", "--list", "agent/feature-run-1"])?
            .trim()
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn prepare_cancelled_before_create_keeps_record_without_workspace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    let planned = workspace::plan_workspace(
        "run-11",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/cancelled"),
        &home,
    )?
    .expect("worktree mode plans a record");
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-11").await?;

    let error = workspace::prepare(&agents, "run-11", &planned, "codex", &env, &always)
        .await
        .expect_err("a cancelled preparation must not proceed");
    assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
    let persisted = persisted_state(&home)?;
    let on_disk = persisted.runs.get("run-11").expect("run is persisted");
    assert_eq!(on_disk.phase, RunPhase::Preparing);
    assert_eq!(on_disk.workspace.as_ref(), Some(&planned));
    assert!(
        !planned.path.exists(),
        "no worktree exists when cancelled before create"
    );
    let worktrees = git(&source, &["worktree", "list", "--porcelain"])?;
    assert!(!worktrees.contains(&planned.path.display().to_string()));
    Ok(())
}

#[tokio::test]
async fn prepare_cancelled_after_create_skips_repair() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    let planned = workspace::plan_workspace(
        "run-12",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/cancel-late"),
        &home,
    )?
    .expect("worktree mode plans a record");
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-12").await?;

    // The first check runs before create and passes; the second runs between create and repair.
    let checks = AtomicUsize::new(0);
    let cancel = || checks.fetch_add(1, Ordering::SeqCst) >= 1;
    let error = workspace::prepare(&agents, "run-12", &planned, "codex", &env, &cancel)
        .await
        .expect_err("cancellation after create must stop preparation");
    assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
    assert_eq!(checks.load(Ordering::SeqCst), 2);
    assert!(
        planned.path.join("README.md").is_file(),
        "create ran before the cancel"
    );
    assert!(
        !planned.path.join(".mcp.json").exists(),
        "repair must not run after cancel"
    );
    let persisted = persisted_state(&home)?;
    let on_disk = persisted.runs.get("run-12").expect("run is persisted");
    assert_eq!(on_disk.phase, RunPhase::Preparing);
    // Create ran before the cancel, so the persisted record marks the tree as made.
    let expected = created_workspace(planned.clone())?;
    assert_eq!(on_disk.workspace.as_ref(), Some(&expected));
    Ok(())
}

#[tokio::test]
async fn dormant_checkout_retirement_preserves_node_creation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    git(&source, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    git(&source, &["config", "filter.fixture.clean", "cat"])?;
    let home = canonical_home(root.path())?;
    let run_id = "preflight-dormant";
    let mut request = worktree_spawn("agent/dormant");
    request.base_branch = Some("origin/main".into());
    let planned = workspace::plan_workspace(run_id, PROJECT_ID, &source, &request, &home)?
        .context("managed workspace must be planned")?;
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, run_id).await?;
    let hooks = home.join("hooks");
    let claude = root.path().join("claude.json");
    let env = repair_env(&home, &hooks, &claude);

    workspace::prepare(&agents, run_id, &planned, "codex", &env, &|| false).await?;

    assert!(planned.path.is_dir());
    let state = persisted_state(&home)?;
    let created = state.runs[run_id]
        .workspace
        .as_ref()
        .context("created workspace")?;
    assert!(created.created);
    assert!(created.removal_witness.is_none());
    assert!(workspace::remove(created).await.is_err());
    assert!(planned.path.is_dir());
    assert!(
        !git(&source, &["branch", "--list", &planned.branch_name])?
            .trim()
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn clone_prepared_with_record_first() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    let planned = workspace::plan_workspace(
        "run-2",
        PROJECT_ID,
        &source,
        &clone_spawn("agent/clone"),
        &home,
    )?
    .expect("clone mode plans a record");
    assert_eq!(
        planned.path,
        home.join("clones").join(PROJECT_ID).join("run-2")
    );
    assert_eq!(planned.branch_name, "agent/clone-run-2");

    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-2").await?;

    let broken = WorkspaceRecord {
        base_branch: Some("no-such-base".into()),
        ..planned.clone()
    };
    workspace::prepare(&agents, "run-2", &broken, "codex", &env, &never)
        .await
        .expect_err("a missing base must fail preparation");
    let persisted = persisted_state(&home)?;
    let on_disk = persisted.runs.get("run-2").expect("run is persisted");
    assert_eq!(on_disk.phase, RunPhase::Preparing);
    assert_eq!(on_disk.workspace.as_ref(), Some(&broken));
    assert!(!broken.path.exists(), "no clone exists when git fails");

    workspace::prepare(&agents, "run-2", &planned, "codex", &env, &never).await?;
    assert!(planned.path.join("README.md").is_file());
    assert_eq!(
        git(&planned.path, &["rev-parse", "--abbrev-ref", "HEAD"])?.trim(),
        planned.branch_name
    );
    Ok(())
}

#[tokio::test]
async fn workspace_repair_per_provider() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    fs::create_dir_all(source.join(".claude"))?;
    fs::write(
        source.join(".claude/settings.json"),
        "{\"from\": \"source\"}\n",
    )?;
    fs::create_dir_all(source.join(".codex"))?;
    fs::write(source.join(".codex/config.toml"), "model = \"fixture\"\n")?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    for provider in ["claude", "codex", "grok", "droid", "agy"] {
        let workspace = clone_of(
            &source,
            &home.join("worktrees").join(PROJECT_ID).join(provider),
        )?;
        repair::repair(&source, &workspace, provider, &env).await?;

        assert!(
            workspace.join(".gobby/project.json").is_file(),
            "{provider}: project json"
        );
        assert!(
            workspace.join(".gobby/isolation.json").is_file(),
            "{provider}: isolation marker"
        );
        assert!(
            workspace.join(".mcp.json").is_file(),
            "{provider}: MCP config"
        );
        assert!(
            is_git_ignored(&workspace, ".mcp.json"),
            "{provider}: .mcp.json excluded"
        );
        assert!(
            is_git_ignored(&workspace, ".gobby/project.json"),
            "{provider}: project json excluded"
        );
        match provider {
            "claude" => {
                assert_eq!(
                    fs::read(workspace.join(".claude/settings.json"))?,
                    b"{\"from\": \"source\"}\n"
                );
                assert!(
                    is_git_ignored(&workspace, ".claude/settings.json"),
                    "claude: excluded"
                );
                assert!(!workspace.join(".codex").exists());
                assert!(!workspace.join(".factory").exists());
            }
            "codex" => {
                assert_eq!(
                    fs::read(workspace.join(".codex/config.toml"))?,
                    b"model = \"fixture\"\n"
                );
                assert!(
                    is_git_ignored(&workspace, ".codex/config.toml"),
                    "codex: excluded"
                );
                assert!(!workspace.join(".claude").exists());
                assert!(!workspace.join(".factory").exists());
            }
            "droid" => {
                assert!(workspace.join(".factory/hooks/hooks.json").is_file());
                assert!(!workspace.join(".claude").exists());
                assert!(!workspace.join(".codex").exists());
            }
            _ => {
                // grok and agy have no hook directory to copy.
                for dir in [".claude", ".codex", ".factory"] {
                    assert!(!workspace.join(dir).exists(), "{provider}: no {dir}");
                }
            }
        }
    }
    Ok(())
}

/// Repair reads the source's project metadata under its guard, before it writes anything.
#[tokio::test]
async fn workspace_repair_refuses_unreadable_project_metadata() -> Result<()> {
    for refusal in ["PendingRecovery", "LockDeadline", "Malformed", "NotObject"] {
        let root = tempfile::tempdir()?;
        let source = source_repo(root.path())?;
        fs::create_dir_all(source.join(".claude"))?;
        fs::write(source.join(".claude/settings.json"), "{}\n")?;
        let project = source.join(".gobby/project.json");
        let mut held = None;
        match refusal {
            "PendingRecovery" => pending_recovery(&source)?,
            "LockDeadline" => {
                held = Some(
                    gobby_core::project_metadata::lock(&source, Duration::ZERO)
                        .expect("the test takes the free lock"),
                );
            }
            "Malformed" => fs::write(&project, "{")?,
            _ => fs::write(&project, "[]")?,
        }
        let home = canonical_home(root.path())?;
        let claude_json = root.path().join("claude.json");
        let hooks_dir = home.join("hooks");
        let env = repair_env(&home, &hooks_dir, &claude_json);
        let workspace = clone_of(&source, &home.join("workspace"))?;

        let outcome = repair::repair(&source, &workspace, "claude", &env).await;
        drop(held);

        let error = outcome.expect_err(refusal);
        assert!(format!("{error:#}").contains(refusal), "{error:#}");
        for unwritten in [".gobby", ".claude", ".mcp.json"] {
            assert!(
                !workspace.join(unwritten).exists(),
                "{refusal}: {unwritten} was written"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn workspace_repair_without_project_metadata_writes_no_marker() -> Result<()> {
    for absent in [".gobby/project.json", ".gobby"] {
        let root = tempfile::tempdir()?;
        let source = source_repo(root.path())?;
        fs::remove_file(source.join(".gobby/project.json"))?;
        if absent == ".gobby" {
            fs::remove_dir(source.join(".gobby"))?;
        }
        let home = canonical_home(root.path())?;
        let claude_json = root.path().join("claude.json");
        let hooks_dir = home.join("hooks");
        let env = repair_env(&home, &hooks_dir, &claude_json);
        let workspace = clone_of(&source, &home.join("workspace"))?;

        repair::repair(&source, &workspace, "claude", &env).await?;

        assert!(workspace.join(".mcp.json").is_file(), "{absent}");
        for unwritten in [".gobby/project.json", ".gobby/isolation.json"] {
            assert!(
                !workspace.join(unwritten).exists(),
                "{absent}: {unwritten} was written"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_removal_keeps_record_and_retries() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    let record = workspace::plan_workspace(
        "run-4",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/removal"),
        &home,
    )?
    .expect("worktree mode plans a record");
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-4").await?;
    workspace::prepare(&agents, "run-4", &record, "codex", &env, &never).await?;
    {
        let mut state = agents.state.lock().await;
        // The queued record is the one the create marked as made, as `to_removals` would copy it.
        let created = state.runs["run-4"]
            .workspace
            .clone()
            .context("created workspace")?;
        state.removals.insert("run-4".into(), created);
        state.commit(&agents.home, &agents.changed)?;
    }

    // A read-only parent makes the worktree removal fail.
    let parent = record
        .path
        .parent()
        .expect("workspace has a parent")
        .to_path_buf();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))?;
    workspace::retry_removals(&agents).await?;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))?;
    assert!(
        agents.state.lock().await.removals.contains_key("run-4"),
        "a failed removal keeps its record"
    );
    assert!(record.path.exists(), "a failed removal leaves the worktree");

    workspace::retry_removals(&agents).await?;
    assert!(
        !agents.state.lock().await.removals.contains_key("run-4"),
        "a successful retry deletes the record"
    );
    assert!(!record.path.exists());
    assert!(
        git(&source, &["branch", "--list", "agent/removal-run-4"])?
            .trim()
            .is_empty()
    );

    let gone = WorkspaceRecord {
        path: root.path().join("never-created"),
        branch_name: "agent/never-created".into(),
        ..record.clone()
    };
    workspace::remove(&gone).await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    AfterRecord,
    AfterWorktreeAdd,
    DuringRemoval,
}

#[tokio::test]
async fn restart_at_each_boundary_cleans_up() -> Result<()> {
    for boundary in [
        Boundary::AfterRecord,
        Boundary::AfterWorktreeAdd,
        Boundary::DuringRemoval,
    ] {
        let root = tempfile::tempdir()?;
        let source = source_repo(root.path())?;
        let home = canonical_home(root.path())?;
        let record = workspace::plan_workspace(
            "run-5",
            PROJECT_ID,
            &source,
            &worktree_spawn("agent/restart"),
            &home,
        )?
        .expect("worktree mode plans a record");
        // Only a boundary past create has a tree this run made.
        let mut record = record;
        if boundary != Boundary::AfterRecord {
            add_worktree(&source, &record)?;
            record = created_workspace(record)?;
        }
        {
            let agents = NodeAgents::open(&home)?;
            let mut state = agents.state.lock().await;
            match boundary {
                Boundary::AfterRecord | Boundary::AfterWorktreeAdd => {
                    state.runs.insert(
                        "run-5".into(),
                        run(RunPhase::Preparing, Some(record.clone())),
                    );
                }
                Boundary::DuringRemoval => {
                    state.removals.insert("run-5".into(), record.clone());
                }
            }
            state.commit(&agents.home, &agents.changed)?;
        }

        // Restart settles preparing runs without queuing their trees; only a queued removal runs.
        let agents = NodeAgents::open(&home)?;
        workspace::retry_removals(&agents).await?;
        assert!(
            agents.state.lock().await.removals.is_empty(),
            "{boundary:?}: nothing stays queued"
        );
        assert!(
            persisted_state(&home)?.removals.is_empty(),
            "{boundary:?}: the empty queue is persisted"
        );
        let created = boundary != Boundary::AfterRecord;
        let kept = created && boundary != Boundary::DuringRemoval;
        assert_eq!(
            record.path.exists(),
            kept,
            "{boundary:?}: the worktree stays unless its removal was queued"
        );
        let branch = git(&source, &["branch", "--list", record.branch_name.as_str()])?;
        assert_eq!(
            !branch.trim().is_empty(),
            kept,
            "{boundary:?}: the branch stays with its worktree"
        );
    }
    Ok(())
}

#[tokio::test]
async fn acknowledged_exit_keeps_run_created_worktree() -> Result<()> {
    for dirty in [false, true] {
        let root = tempfile::tempdir()?;
        let source = source_repo(root.path())?;
        let home = canonical_home(root.path())?;
        let claude_json = root.path().join("claude.json");
        let hooks_dir = home.join("hooks");
        let env = repair_env(&home, &hooks_dir, &claude_json);
        let record = workspace::plan_workspace(
            "run-7",
            PROJECT_ID,
            &source,
            &worktree_spawn("agent/exit"),
            &home,
        )?
        .expect("worktree mode plans a record");
        let agents = NodeAgents::open(&home)?;
        accept_run(&agents, "run-7").await?;
        workspace::prepare(&agents, "run-7", &record, "codex", &env, &never).await?;
        if dirty {
            fs::write(record.path.join("uncommitted.txt"), "work")?;
        }
        {
            let mut state = agents.state.lock().await;
            state.runs.get_mut("run-7").expect("run is accepted").phase = RunPhase::Exited;
            state.acknowledge_exit("run-7");
            state.commit(&agents.home, &agents.changed)?;
        }
        workspace::retry_removals(&agents).await?;
        assert!(
            agents.state.lock().await.removals.is_empty(),
            "dirty={dirty}: an acknowledged exit queues nothing"
        );
        assert!(
            record.path.exists(),
            "dirty={dirty}: an acknowledged exit keeps its worktree"
        );
        assert!(
            !git(&source, &["branch", "--list", "agent/exit-run-7"])?
                .trim()
                .is_empty(),
            "dirty={dirty}: an acknowledged exit keeps its branch"
        );
    }
    Ok(())
}

#[tokio::test]
async fn failed_create_keeps_preexisting_branch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);
    git(&source, &["branch", "agent/collide-run-8"])?;
    let record = workspace::plan_workspace(
        "run-8",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/collide-run-8"),
        &home,
    )?
    .expect("worktree mode plans a record");
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-8").await?;
    assert!(
        workspace::prepare(&agents, "run-8", &record, "codex", &env, &never)
            .await
            .is_err(),
        "create refuses a branch that already exists"
    );
    {
        // The boot-failure path queues the run's record, as record_failure does.
        let mut state = agents.state.lock().await;
        state.to_removals("run-8");
        state.commit(&agents.home, &agents.changed)?;
    }
    workspace::retry_removals(&agents).await?;
    assert!(
        !git(&source, &["branch", "--list", "agent/collide-run-8"])?
            .trim()
            .is_empty(),
        "a failed create must not delete a branch it did not create"
    );
    Ok(())
}

#[tokio::test]
async fn failed_create_keeps_an_unrelated_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);
    git(&source, &["branch", "agent/unrelated-run-9"])?;
    let record = workspace::plan_workspace(
        "run-9",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/unrelated-run-9"),
        &home,
    )?
    .expect("worktree mode plans a record");
    // An unrelated directory already occupies the path the run would take.
    fs::create_dir_all(&record.path)?;
    fs::write(record.path.join("keep.txt"), "not ours\n")?;
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-9").await?;
    assert!(
        workspace::prepare(&agents, "run-9", &record, "codex", &env, &never)
            .await
            .is_err(),
        "create refuses a path that is already taken"
    );
    {
        // The boot-failure path queues the run's record, as record_failure does.
        let mut state = agents.state.lock().await;
        state.to_removals("run-9");
        state.commit(&agents.home, &agents.changed)?;
    }
    workspace::retry_removals(&agents).await?;
    assert_eq!(
        fs::read_to_string(record.path.join("keep.txt"))?,
        "not ours\n",
        "a failed create must not remove a directory it did not make"
    );
    assert!(
        !git(&source, &["branch", "--list", "agent/unrelated-run-9"])?
            .trim()
            .is_empty(),
        "a failed create must not delete a branch it did not create"
    );
    Ok(())
}

#[tokio::test]
async fn retry_removals_defers_to_a_held_removal_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);
    let record = workspace::plan_workspace(
        "run-locked",
        PROJECT_ID,
        &source,
        &worktree_spawn("agent/locked"),
        &home,
    )?
    .expect("worktree mode plans a record");
    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-locked").await?;
    workspace::prepare(&agents, "run-locked", &record, "codex", &env, &never).await?;
    {
        let mut state = agents.state.lock().await;
        let created = state.runs["run-locked"]
            .workspace
            .clone()
            .context("created workspace")?;
        state.removals.insert("run-locked".into(), created);
        state.commit(&agents.home, &agents.changed)?;
    }
    // The Python deletion path, or another removal, holds this tree's lock.
    let held = RemovalLock::acquire(&record.path)?.expect("nothing holds the lock yet");
    workspace::retry_removals(&agents).await?;
    assert!(
        agents
            .state
            .lock()
            .await
            .removals
            .contains_key("run-locked"),
        "a busy lock keeps the removal record for a later retry"
    );
    assert!(
        record.path.exists(),
        "a busy lock never touches the worktree"
    );
    drop(held);
    // A child another test forks shares the lock's descriptor until it execs, so the release
    // can trail the drop; a busy retry keeps the record, as the next pass would.
    wait_until(Duration::from_secs(10), || async {
        workspace::retry_removals(&agents).await?;
        Ok(!record.path.exists())
    })
    .await?;
    assert!(
        !agents
            .state
            .lock()
            .await
            .removals
            .contains_key("run-locked"),
        "the retry removes the tree once the lock is free"
    );
    assert!(!record.path.exists());
    Ok(())
}

#[tokio::test]
async fn removal_lock_follows_the_tree_it_guards() -> Result<()> {
    let root = tempfile::tempdir()?;
    let real = root.path().join("real");
    fs::create_dir_all(real.join("wt"))?;
    std::os::unix::fs::symlink(&real, root.path().join("link"))?;

    // Identity: a symlinked parent and its target name the same lock.
    let held = RemovalLock::acquire(&root.path().join("link/wt"))?.context("first lock")?;
    assert!(
        RemovalLock::acquire(&real.join("wt"))?.is_none(),
        "the canonical path sees the symlinked holder's lock"
    );
    // Cancellation: dropping a guard (a cancelled removal) releases the lock. A child another
    // test forks shares the lock's descriptor until it execs, so the release can trail the drop.
    drop(held);
    wait_until(Duration::from_secs(10), || async {
        Ok(RemovalLock::acquire(&real.join("wt"))?.is_some())
    })
    .await
    .context("a dropped guard releases the lock")?;

    // A missing tree: the lock is released and its file is removed, as nothing is left to guard.
    let gone = real.join("gone");
    let lock_file = real.join(".gone.removal.lock");
    drop(RemovalLock::acquire(&gone)?.context("missing tree lock")?);
    assert!(
        !lock_file.exists(),
        "a lock on a missing tree leaves no lock file behind"
    );

    // A missing parent has no tree to race for, so the lock is granted without a file.
    assert!(RemovalLock::acquire(&root.path().join("nowhere/tree"))?.is_some());
    Ok(())
}

#[tokio::test]
async fn droid_hooks_match_python_golden() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let workspace = clone_of(&source, &root.path().join("workspace"))?;
    let hooks = workspace.join(".factory/hooks/hooks.json");
    fs::create_dir_all(hooks.parent().expect("hooks file has a parent"))?;
    fs::copy(golden_path("droid_hooks_existing.json"), &hooks)?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = PathBuf::from(FIXTURE_HOOKS_DIR);
    let env = RepairEnv {
        home: Path::new(FIXTURE_HOME),
        hooks_dir: &hooks_dir,
        claude_json: &claude_json,
        uv: None,
        seed_timeout: Duration::from_secs(1),
    };

    repair::repair(&source, &workspace, "droid", &env).await?;

    assert_eq!(
        fs::read(&hooks)?,
        fs::read(golden_path("droid_hooks.json"))?,
        "the droid hooks file matches the Python golden byte for byte"
    );
    Ok(())
}

fn python_workspace(
    source: &Path,
    home: &Path,
    name: &str,
    pyproject: bool,
    lock: bool,
) -> Result<PathBuf> {
    let workspace = clone_of(source, &home.join("worktrees").join(PROJECT_ID).join(name))?;
    if pyproject {
        fs::write(
            workspace.join("pyproject.toml"),
            "[project]\nname = \"fixture\"\nversion = \"0.0.0\"\n",
        )?;
    }
    if lock {
        fs::write(workspace.join("uv.lock"), "version = 1\n")?;
    }
    Ok(workspace)
}

#[tokio::test]
async fn python_seed_matches_python_steps() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let cache = root.path().join("uv-cache");
    fs::create_dir_all(&cache)?;

    let workspace = python_workspace(&source, &home, "full", true, true)?;
    let (uv, log) = fake_uv(&root.path().join("uv-full"), &cache, "exit 0")?;
    let env = RepairEnv {
        uv: Some(uv.as_path()),
        ..repair_env(&home, &hooks_dir, &claude_json)
    };
    repair::repair(&source, &workspace, "codex", &env).await?;
    let sync = sync_block(&log);
    let argv = format!(
        "[sync] [--offline] [--frozen] [--no-progress] [--link-mode] [copy] [--cache-dir] [{}]",
        cache.display()
    );
    assert!(sync.starts_with(&argv), "full seed argv: {sync}");
    assert!(sync.contains("UV_PYTHON_DOWNLOADS=never"), "{sync}");
    for cleared in [
        "UV_CACHE_DIR",
        "UV_PROJECT_ENVIRONMENT",
        "VIRTUAL_ENV",
        "VIRTUAL_ENV_PROMPT",
    ] {
        assert!(
            sync.contains(&format!("{cleared}=unset")),
            "{cleared} is cleared: {sync}"
        );
    }

    // Each of these skips the seed: no pyproject.toml, no uv.lock, no uv, no cache directory.
    for (name, pyproject, lock, with_uv, cache_exists) in [
        ("no-pyproject", false, true, true, true),
        ("no-lock", true, false, true, true),
        ("no-uv", true, true, false, true),
        ("no-cache", true, true, true, false),
    ] {
        let workspace = python_workspace(&source, &home, name, pyproject, lock)?;
        let cache_dir = if cache_exists {
            cache.clone()
        } else {
            root.path().join("never-created")
        };
        let (uv_bin, uv_log) = fake_uv(
            &root.path().join(format!("uv-{name}")),
            &cache_dir,
            "exit 0",
        )?;
        let env = RepairEnv {
            uv: with_uv.then_some(uv_bin.as_path()),
            ..repair_env(&home, &hooks_dir, &claude_json)
        };
        repair::repair(&source, &workspace, "codex", &env).await?;
        assert!(
            sync_block(&uv_log).is_empty(),
            "{name}: the seed is skipped"
        );
        assert!(
            workspace.join(".mcp.json").is_file(),
            "{name}: repair continues"
        );
    }

    // A failing sync only warns; repair keeps going.
    let workspace = python_workspace(&source, &home, "failed-sync", true, true)?;
    let (uv_bin, uv_log) = fake_uv(&root.path().join("uv-failed"), &cache, "exit 1")?;
    let env = RepairEnv {
        uv: Some(uv_bin.as_path()),
        ..repair_env(&home, &hooks_dir, &claude_json)
    };
    repair::repair(&source, &workspace, "codex", &env).await?;
    assert!(!sync_block(&uv_log).is_empty(), "failed-sync: sync ran");
    assert!(
        workspace.join(".mcp.json").is_file(),
        "a failed sync leaves repair running"
    );

    // A sync past its timeout is abandoned, not awaited. The sync would run 60 s and the 200 ms
    // timeout fires first; the 30 s bound leaves headroom for repair's other steps under load.
    let workspace = python_workspace(&source, &home, "timeout", true, true)?;
    let (uv_bin, uv_log) = fake_uv(&root.path().join("uv-timeout"), &cache, "sleep 60")?;
    let env = RepairEnv {
        uv: Some(uv_bin.as_path()),
        seed_timeout: Duration::from_millis(200),
        ..repair_env(&home, &hooks_dir, &claude_json)
    };
    let started = Instant::now();
    repair::repair(&source, &workspace, "codex", &env).await?;
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "a timed-out sync is abandoned, not awaited"
    );
    assert!(!sync_block(&uv_log).is_empty(), "timeout: sync ran");
    assert!(
        workspace.join(".mcp.json").is_file(),
        "a timed-out sync leaves repair running"
    );
    Ok(())
}

#[tokio::test]
async fn timed_out_sync_leaves_no_child_running() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let cache = root.path().join("uv-cache");
    fs::create_dir_all(&cache)?;

    // The sync starts a child that outlives uv, then blocks past the seed timeout.
    let child_pid = root.path().join("sync-child.pid");
    let body = format!("sleep 60 &\necho $! > '{}'\nwait", child_pid.display());
    let workspace = python_workspace(&source, &home, "orphan", true, true)?;
    let (uv, _log) = fake_uv(&root.path().join("uv-orphan"), &cache, &body)?;
    let env = RepairEnv {
        uv: Some(uv.as_path()),
        seed_timeout: Duration::from_secs(2),
        ..repair_env(&home, &hooks_dir, &claude_json)
    };
    repair::repair(&source, &workspace, "codex", &env).await?;

    let pid: libc::pid_t = fs::read_to_string(&child_pid)
        .context("the sync never started its child")?
        .trim()
        .parse()?;
    let stopped = wait_until(Duration::from_secs(5), || async { Ok(!process_alive(pid)) }).await;
    let alive = process_alive(pid);
    if alive {
        // SAFETY: the pid is the test's own `sleep`, so killing it cannot hit another process.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(
        stopped.is_ok() && !alive,
        "a timed-out sync leaves no child running (pid {pid})"
    );
    Ok(())
}

/// Poll external kernel state with a bounded deadline, rather than assuming a delay suffices.
async fn wait_until<F, Fut>(limit: Duration, mut ready: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    tokio::time::timeout(limit, async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            if ready().await? {
                return Ok(());
            }
            poll.tick().await;
        }
    })
    .await
    .context("condition did not become ready before the deadline")?
}

#[tokio::test]
async fn mcp_config_names_gmcp() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let hooks_dir = home.join("hooks");
    let claude_json = root.path().join("claude.json");
    let workspace = clone_of(
        &source,
        &home.join("worktrees").join(PROJECT_ID).join("mcp"),
    )?;
    fs::write(
        workspace.join(".mcp.json"),
        r#"{"mcpServers": {"other": {"command": "other-bin", "args": []}}}"#,
    )?;
    fs::write(
        &claude_json,
        r#"{"projects": {"/elsewhere": {"mcpServers": {"keep": {"command": "keep-bin", "args": []}}}}}"#,
    )?;
    let env = repair_env(&home, &hooks_dir, &claude_json);

    repair::repair(&source, &workspace, "claude", &env).await?;

    let gmcp = json!({"command": home.join("bin/gmcp").display().to_string(), "args": []});
    let mcp: Value = serde_json::from_slice(&fs::read(workspace.join(".mcp.json"))?)?;
    assert_eq!(mcp["mcpServers"]["gobby"], gmcp);
    assert_eq!(
        mcp["mcpServers"]["other"]["command"], "other-bin",
        "other servers are kept"
    );

    let claude: Value = serde_json::from_slice(&fs::read(&claude_json)?)?;
    assert_eq!(
        claude["projects"]["/elsewhere"]["mcpServers"]["keep"]["command"],
        "keep-bin"
    );
    assert_eq!(
        claude["projects"][workspace.display().to_string()]["mcpServers"]["gobby"],
        gmcp
    );
    assert!(
        !root.path().join("claude.json.lock").exists(),
        "the mkdir lock is released"
    );
    Ok(())
}

#[tokio::test]
async fn existing_workspace_used_in_place() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source_repo(root.path())?;
    let home = canonical_home(root.path())?;
    let claude_json = root.path().join("claude.json");
    let hooks_dir = home.join("hooks");
    let env = repair_env(&home, &hooks_dir, &claude_json);

    // A worktree from an earlier run, with uncommitted work in it.
    let earlier = home.join("worktrees").join(PROJECT_ID).join("earlier-run");
    fs::create_dir_all(earlier.parent().expect("workspace has a parent"))?;
    let earlier_path = earlier.display().to_string();
    git(
        &source,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/resume",
            earlier_path.as_str(),
            "main",
        ],
    )?;
    fs::write(earlier.join("scratch.txt"), "uncommitted\n")?;
    let worktrees_before = git(&source, &["worktree", "list", "--porcelain"])?;
    let branches_before = git(&source, &["branch", "--list"])?;

    let record = workspace::plan_workspace(
        "run-10",
        PROJECT_ID,
        &source,
        &existing_spawn(&earlier, "agent/resume"),
        &home,
    )?
    .expect("an existing workspace plans a record");
    assert_eq!(record.path, earlier);
    assert_eq!(record.mode, WorkspaceMode::Worktree);
    assert_eq!(record.branch_name, "agent/resume");
    assert_eq!(record.base_branch, None);
    assert!(record.reused);

    let agents = NodeAgents::open(&home)?;
    accept_run(&agents, "run-10").await?;
    workspace::prepare(&agents, "run-10", &record, "codex", &env, &never).await?;

    assert_eq!(
        fs::read_to_string(earlier.join("scratch.txt"))?,
        "uncommitted\n"
    );
    assert_eq!(
        git(&source, &["worktree", "list", "--porcelain"])?,
        worktrees_before
    );
    assert_eq!(git(&source, &["branch", "--list"])?, branches_before);
    assert!(
        earlier.join(".gobby/project.json").is_file(),
        "repair runs on the reused path"
    );

    // A missing path, or one outside the worktrees and clones roots, fails naming the path.
    let missing = home.join("worktrees").join(PROJECT_ID).join("gone");
    let err = workspace::plan_workspace(
        "run-11",
        PROJECT_ID,
        &source,
        &existing_spawn(&missing, "agent/gone"),
        &home,
    )
    .expect_err("a missing existing path fails preparation");
    assert!(
        format!("{err:#}").contains(&missing.display().to_string()),
        "{err:#}"
    );

    let outside_dir = root.path().join("elsewhere");
    fs::create_dir_all(&outside_dir)?;
    let outside = fs::canonicalize(&outside_dir)?;
    let err = workspace::plan_workspace(
        "run-12",
        PROJECT_ID,
        &source,
        &existing_spawn(&outside, "agent/outside"),
        &home,
    )
    .expect_err("a path outside the roots fails preparation");
    assert!(
        format!("{err:#}").contains(&outside.display().to_string()),
        "{err:#}"
    );
    Ok(())
}

// Plan 2.4: the spawn-time SRT policy. The corpus holds the Python oracle's
// placeholder-form output; each case fills the placeholders with this host's tree.

const SRT_RUN_ID: &str = "node-srt-corpus";
const SRT_FIXTURE_CHECKOUT: &str = "/gobby-srt-fixture/checkout";
const SRT_PROVIDERS: [&str; 5] = ["claude", "codex", "grok", "droid", "agy"];

fn srt_corpus() -> Result<Value> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/node_srt/corpus.json");
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

fn srt_entries<'a>(corpus: &'a Value, key: &str) -> Result<&'a [Value]> {
    corpus[key]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("corpus {key} is not an array"))
}

fn srt_case_inputs(corpus: &Value, name: &str) -> Result<Value> {
    let case = srt_entries(corpus, "cases")?
        .iter()
        .find(|case| case["name"] == name)
        .with_context(|| format!("corpus has no case {name}"))?;
    Ok(case["inputs"].clone())
}

fn srt_text(value: &Value, key: &str) -> Result<String> {
    Ok(value[key]
        .as_str()
        .with_context(|| format!("corpus field {key} is not a string"))?
        .to_owned())
}

fn srt_host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn srt_case_on_host(case: &Value) -> bool {
    case["platform"]
        .as_str()
        .is_none_or(|platform| platform == srt_host_platform())
}

/// One case's tree, named the way the Python replay names its layout.
struct SrtTree {
    layout: BTreeMap<&'static str, String>,
}

impl SrtTree {
    fn new(case_dir: &Path) -> Result<Self> {
        fs::create_dir_all(case_dir)?;
        let root = fs::canonicalize(case_dir)?;
        let gobby_home = root.join("gobby-home");
        let workspace = root.join("workspace");
        let uid = fs::metadata(&root)?.uid();
        let named = [
            ("home", root.join("home")),
            ("gobby_home", gobby_home.clone()),
            ("bound_home", root.join("bound-daemon")),
            ("bound_bootstrap", root.join("bound-daemon/startup.yaml")),
            ("workspace", workspace.clone()),
            ("main", root.join("main")),
            ("bin", root.join("bin")),
            ("tmp", root.join("tmp")),
            ("darwin_temp", root.join("darwin-temp")),
            ("darwin_cache", root.join("darwin-cache")),
            // The passwd account home, distinct from HOME: the operator root comes from it.
            ("operator_home", root.join("operator-home")),
            ("run_root", gobby_home.join("run/sandbox").join(SRT_RUN_ID)),
            (
                "srt_socket",
                fs::canonicalize("/tmp")?.join(format!("gobby-srt-{uid}")),
            ),
        ];
        let mut layout: BTreeMap<&'static str, String> = named
            .into_iter()
            .map(|(name, path)| (name, path.display().to_string()))
            .collect();
        // The oracle also emits the unresolved spelling of the socket root.
        layout.insert("srt_socket_literal", format!("/tmp/gobby-srt-{uid}"));
        layout.insert("checkout", checkout_component(&workspace));
        layout.insert(
            "gcode_runtime",
            gobby_home
                .join("gcode-runtime")
                .join(gcode_runtime_digest(&workspace))
                .display()
                .to_string(),
        );
        Ok(Self { layout })
    }

    fn path(&self, name: &str) -> PathBuf {
        PathBuf::from(&self.layout[name])
    }

    fn fill_text(&self, text: &str) -> String {
        self.layout
            .iter()
            .fold(text.to_owned(), |text, (name, real)| {
                text.replace(&format!("{{{name}}}"), real)
            })
    }

    fn fill(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.fill_text(text)),
            Value::Array(items) => Value::Array(items.iter().map(|item| self.fill(item)).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), self.fill(item)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// Create the directories, provider executables, repositories and project
    /// config that the case's inputs name.
    fn materialize(&self, inputs: &Value) -> Result<()> {
        for name in ["home", "gobby_home", "bin", "tmp", "workspace", "main"] {
            fs::create_dir_all(self.path(name))?;
        }
        // The node refuses a build root it cannot find, so the default cache exists first.
        fs::create_dir_all(self.path("gobby_home").join("cache"))?;
        for relative in srt_entries(inputs, "home_tree")? {
            let relative = relative
                .as_str()
                .context("home_tree entry is not a string")?;
            fs::create_dir_all(self.path("home").join(relative))?;
        }
        for provider in SRT_PROVIDERS {
            let executable = self.path("bin").join(provider);
            fs::write(&executable, "#!/bin/sh\n")?;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
        }
        for repo in [self.path("workspace"), self.path("main")] {
            git(&repo, &["init", "-q"])?;
        }
        if let Some(project) = inputs.get("project_json").filter(|value| !value.is_null()) {
            let config = self.path("main").join(".gobby");
            fs::create_dir_all(&config)?;
            fs::write(config.join("project.json"), serde_json::to_vec(project)?)?;
        }
        Ok(())
    }
}

/// Build the policy inputs from a case's placeholder-form inputs.
fn srt_policy_inputs(tree: &SrtTree, inputs: &Value) -> Result<PolicyInputs> {
    let filled = tree.fill(inputs);
    Ok(PolicyInputs {
        provider: srt_text(&filled, "provider")?,
        sandbox: serde_json::from_value(filled["sandbox"].clone())?,
        source_root: PathBuf::from(srt_text(&filled, "source_root")?),
        project_id: srt_text(&filled, "project_id")?,
        project_name: srt_text(&filled, "project_name")?,
        session_id: srt_text(&filled, "session_id")?,
        workspace: PathBuf::from(srt_text(&filled, "workspace")?),
        home: tree.path("home"),
        gobby_home: tree.path("gobby_home"),
        // The default build root, the gobby cache, which the corpus oracle expects.
        build_root: tree.path("gobby_home").join("cache"),
        credential_authority_roots: serde_json::from_value(
            filled
                .get("credential_authority_roots")
                .cloned()
                .unwrap_or(json!([])),
        )?,
        operator_bootstrap: Some(
            tree.path("operator_home")
                .join(".gobby")
                .join("bootstrap.yaml"),
        ),
        env: serde_json::from_value(filled["env"].clone())?,
        explicit_provider_controls: Default::default(),
        provider_executable: Some(PathBuf::from(srt_text(&filled, "provider_executable")?)),
        // The corpus oracle runs without the socket grant, as the Python oracle does when it
        // passes no socket.
        allow_run_unix_sockets: false,
        daemon_port: u16::try_from(filled["daemon_port"].as_u64().context("daemon_port")?)?,
        websocket_port: u16::try_from(
            filled["websocket_port"]
                .as_u64()
                .context("websocket_port")?,
        )?,
        run_id: srt_text(&filled, "run_id")?,
        prewarm_pre_commit_store: filled["prewarm_pre_commit_store"]
            .as_bool()
            .context("prewarm_pre_commit_store is not a bool")?,
        platform: srt_host_platform().to_string(),
        darwin_user_dirs: Some([tree.path("darwin_temp"), tree.path("darwin_cache")]),
        // Null on every case but the workspace one: `as_str`/`as_u64` read null as absent.
        definition: filled["definition"].as_str().map(str::to_owned),
        session_seq: filled["session_seq"].as_u64(),
        epic_seq: filled["epic_seq"].as_u64(),
        persistent_workspace: filled["persistent_workspace"].as_bool().unwrap_or(false),
        read_all_agent_workspaces: filled["read_all_agent_workspaces"]
            .as_bool()
            .unwrap_or(false),
        predecessor_workspace_folders: serde_json::from_value(
            filled
                .get("predecessor_workspace_folders")
                .cloned()
                .unwrap_or(json!([])),
        )?,
        endpoint_host: None,
    })
}

fn srt_covered(grants: &[String], path: &Path) -> bool {
    grants.iter().any(|grant| path.starts_with(grant))
}

/// A JSON string as Python's `json.dumps` writes it with `ensure_ascii`: printable
/// ASCII stays literal, and every other character becomes `\uXXXX`, as surrogate
/// pairs above the BMP.
fn srt_json_string(text: &str) -> String {
    let mut escaped = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{8}' => escaped.push_str("\\b"),
            '\u{c}' => escaped.push_str("\\f"),
            ' '..='~' => escaped.push(character),
            _ => {
                let mut units = [0; 2];
                for unit in character.encode_utf16(&mut units) {
                    escaped.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    escaped.push('"');
    escaped
}

/// Render JSON with sorted keys and no spaces, as Python's `json.dumps` does with
/// `sort_keys=True, separators=(",", ":")`.
fn srt_canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let fields = entries
                .into_iter()
                .map(|(key, item)| format!("{}:{}", srt_json_string(key), srt_canonical(item)))
                .collect::<Vec<_>>();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items = items.iter().map(srt_canonical).collect::<Vec<_>>();
            format!("[{}]", items.join(","))
        }
        Value::String(text) => srt_json_string(text),
        scalar => scalar.to_string(),
    }
}

/// Keep the first of each repeated entry, as the oracle's `deny_paths` does. On
/// Linux the two SRT socket aliases fill to one path, so the corpus repeats it.
fn srt_dedupe(entries: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    entries
        .into_iter()
        .filter(|entry| seen.insert(entry.clone()))
        .collect()
}

/// Assert platform grants independently before comparing the common policy.
fn srt_portable_settings(tree: &SrtTree, corpus: &Value, settings: &[u8]) -> Result<String> {
    let mut document: Value = serde_json::from_slice(settings)?;
    let platform_paths = tree.fill(&corpus["platform_write_paths"]);
    let grants = srt_entries(&platform_paths, "darwin")?;
    for key in ["allowRead", "allowWrite"] {
        let paths = document["filesystem"][key]
            .as_array_mut()
            .context("filesystem grant list is not an array")?;
        for grant in grants {
            assert_eq!(
                paths.iter().filter(|path| *path == grant).count(),
                usize::from(cfg!(target_os = "macos")),
                "{key}: {grant}"
            );
            paths.retain(|path| path != grant);
        }
    }
    Ok(srt_canonical(&document))
}

/// Expand the oracle's shared deny table and this host's path placeholders.
fn srt_expected_settings(tree: &SrtTree, corpus: &Value, settings: &Value) -> Result<String> {
    let table = srt_entries(corpus, "deny_write_table")?
        .iter()
        .map(|entry| -> Result<String> {
            let entry = entry
                .as_str()
                .context("deny_write_table entry is not a string")?;
            Ok(tree.fill_text(entry))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut document = tree.fill(settings);
    let deny_write = document["filesystem"]["denyWrite"]
        .as_array()
        .context("denyWrite is not an array")?
        .iter()
        .map(|index| -> Result<String> {
            let index = index.as_u64().context("denyWrite index is not a number")?;
            let index = usize::try_from(index)?;
            table
                .get(index)
                .cloned()
                .with_context(|| format!("denyWrite index {index} is outside the table"))
        })
        .collect::<Result<Vec<_>>>()?;
    let deny_read = document["filesystem"]["denyRead"]
        .as_array()
        .context("denyRead is not an array")?
        .iter()
        .map(|entry| -> Result<String> {
            Ok(entry
                .as_str()
                .context("denyRead entry is not a string")?
                .to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    let mut deny_write: Vec<_> = srt_dedupe(deny_write)
        .into_iter()
        .map(Value::String)
        .collect();
    // The recorded corpus initializes plain repositories at these fixture paths.
    let workspace = tree.path("workspace");
    let git_dir = workspace.join(".git");
    if git_dir.is_dir() {
        if cfg!(target_os = "macos") {
            let venv = json!(workspace.join(".venv"));
            let position = deny_write
                .iter()
                .position(|path| path == &venv)
                .context("corpus missing the workspace environment entry")?
                + 1;
            deny_write.splice(
                position..position,
                [
                    json!(git_dir.join("worktrees/*/config.worktree")),
                    json!(git_dir.join("worktrees/*/commondir")),
                    json!(git_dir.join("worktrees/*/gitdir")),
                ],
            );
        }
        deny_write.extend(
            ["config", "config.worktree", "hooks", "commondir", "gitdir"]
                .map(|name| json!({"path": git_dir.join(name), "literal": true})),
        );
    }
    document["filesystem"]["denyRead"] = json!(srt_dedupe(deny_read));
    document["filesystem"]["denyWrite"] = json!(deny_write);
    Ok(srt_canonical(&document))
}

#[test]
fn srt_trusted_credential_authorities_add_to_default_denials() -> Result<()> {
    let corpus = srt_corpus()?;
    let case = srt_entries(&corpus, "cases")?
        .iter()
        .find(|case| srt_case_on_host(case))
        .context("no host corpus case")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(root.path())?;
    tree.materialize(&case["inputs"])?;
    let mut inputs = srt_policy_inputs(&tree, &case["inputs"])?;
    // SRT implicitly grants this directory. Explicit parent grants containing
    // credentials are rejected, while redundant write denies are not rendered.
    let default_write = inputs.home.join(".npm/_logs");
    inputs.gobby_home = default_write.join("runtime");
    inputs.credential_authority_roots.clear();
    let baseline: Value = serde_json::from_slice(&resolve_srt_policy(&inputs)?.settings)?;
    let authorities = [
        default_write.join("bound-authority/startup.yaml"),
        default_write.join("canonical-authority/startup.yaml"),
    ];
    inputs.credential_authority_roots = authorities.to_vec();
    let actual: Value = serde_json::from_slice(&resolve_srt_policy(&inputs)?.settings)?;
    for operation in ["denyRead", "denyWrite"] {
        let before = baseline["filesystem"][operation]
            .as_array()
            .context("baseline deny paths")?;
        let after = actual["filesystem"][operation]
            .as_array()
            .context("authority deny paths")?;
        assert!(
            before.iter().all(|path| after.contains(path)),
            "{operation}: narrowed defaults"
        );
        for path in authorities
            .iter()
            .chain(std::iter::once(&inputs.gobby_home.join("bootstrap.yaml")))
        {
            assert!(
                after.contains(&json!(path)),
                "{operation}: missing {}",
                path.display()
            );
        }
    }
    inputs.credential_authority_roots.clear();
    let default_again: Value = serde_json::from_slice(&resolve_srt_policy(&inputs)?.settings)?;
    assert_eq!(
        default_again, baseline,
        "absent authorities changed default policy"
    );
    Ok(())
}

#[test]
fn srt_gobby_home_override_denies_bound_and_canonical_break_glass_paths() -> Result<()> {
    let corpus = srt_corpus()?;
    let case = srt_entries(&corpus, "cases")?
        .iter()
        .find(|case| srt_case_on_host(case))
        .context("no host corpus case")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(root.path())?;
    tree.materialize(&case["inputs"])?;
    let mut inputs = srt_policy_inputs(&tree, &case["inputs"])?;
    // Both homes sit under SRT's implicit npm-log write grant so the emitted
    // write denies remain observable as well as the read denies.
    let default_write = inputs.home.join(".npm/_logs");
    // The hub supplies the resolved GOBBY_HOME override through this field;
    // child environment entries are not credential-path authority.
    inputs.gobby_home = default_write.join("runtime-home");
    let bound_home = default_write.join("bound-daemon-home");
    let canonical_home = default_write.join("canonical-operator-home");
    inputs.credential_authority_roots = vec![
        bound_home.join("startup.yaml"),
        bound_home.join("break_glass"),
        bound_home.join(".break_glass-staging"),
        canonical_home.join("bootstrap.yaml"),
        canonical_home.join("break_glass"),
        canonical_home.join(".break_glass-staging"),
    ];
    let actual: Value = serde_json::from_slice(&resolve_srt_policy(&inputs)?.settings)?;
    for operation in ["denyRead", "denyWrite"] {
        let paths = actual["filesystem"][operation]
            .as_array()
            .context("credential deny paths")?;
        for name in ["break_glass", ".break_glass-staging"] {
            for authority_home in [&bound_home, &canonical_home] {
                assert!(
                    paths.contains(&json!(authority_home.join(name))),
                    "{operation}: missing {}",
                    authority_home.join(name).display()
                );
            }
            assert!(
                paths.contains(&json!(inputs.gobby_home.join(name))),
                "{operation}: missing runtime-home {}",
                inputs.gobby_home.join(name).display()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn srt_git_workspace_write_policy() -> Result<()> {
    let corpus = srt_corpus()?;
    let case = srt_entries(&corpus, "cases")?
        .iter()
        .find(|case| srt_case_on_host(case))
        .context("no host corpus case")?;
    let root = tempfile::tempdir()?;
    let fixture = root.path().canonicalize()?;
    let tree = SrtTree::new(&fixture)?;
    tree.materialize(&case["inputs"])?;
    let mut inputs = srt_policy_inputs(&tree, &case["inputs"])?;
    let source = source_repo(&fixture)?;
    let linked = fixture.join("linked");
    let sibling = fixture.join("linked sibling [notes]");
    for workspace in [&linked, &sibling] {
        git(
            &source,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--detach",
                workspace.to_str().context("fixture worktree path")?,
            ],
        )?;
    }
    let common = source.join(".git");
    let linked_git = linked.join(git(&linked, &["rev-parse", "--git-dir"])?.trim());
    let sibling_git = sibling.join(git(&sibling, &["rev-parse", "--git-dir"])?.trim());
    assert!(common.is_dir());
    assert!(linked.join(".git").is_file());
    assert!(!common.join("commondir").exists());
    for git_dir in [&common, &linked_git, &sibling_git] {
        assert!(!git_dir.join("config.worktree").exists());
    }

    inputs.source_root = source.clone();
    let mut missing = Vec::new();
    for workspace in [&source, &linked] {
        inputs.workspace = workspace.clone();
        let policy: Value = serde_json::from_slice(&resolve_srt_policy(&inputs)?.settings)?;
        let denied = policy["filesystem"]["denyWrite"]
            .as_array()
            .context("no write policy entries")?;
        let literal_denied = |path: &Path| denied.contains(&json!({"path": path, "literal": true}));
        assert!(
            !denied.contains(&json!(common)) && !literal_denied(&common),
            "the policy must leave the repository directory writable"
        );
        for name in ["config", "config.worktree", "hooks", "commondir"] {
            let path = common.join(name);
            if !literal_denied(&path) {
                missing.push((workspace, path));
            }
        }
        let own_git = if workspace == &linked {
            let dot_git = workspace.join(".git");
            if !literal_denied(&dot_git) {
                missing.push((workspace, dot_git));
            }
            &linked_git
        } else {
            &common
        };
        for name in ["config.worktree", "commondir", "gitdir"] {
            let path = own_git.join(name);
            if !literal_denied(&path) {
                missing.push((workspace, path));
            }
            if inputs.platform == "darwin" {
                let pattern = common.join("worktrees").join("*").join(name);
                if !denied.contains(&json!(pattern)) {
                    missing.push((workspace, pattern));
                }
            }
        }
        for other in [&linked_git, &sibling_git] {
            if other == own_git {
                continue;
            }
            for name in ["config.worktree", "commondir", "gitdir"] {
                let path = other.join(name);
                if !literal_denied(&path) {
                    missing.push((workspace, path));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "missing Git workspace policy entries: {missing:?}"
    );
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("GOBBY_TEST_SRT_HOME") {
        let installation = gobby_daemon::nodes::agents::sandbox::runtime::verify_srt_installation(
            Path::new(&home),
        )?;
        for workspace in [&source, &linked] {
            inputs.workspace = workspace.clone();
            let settings = resolve_srt_policy(&inputs)?.settings;
            check_srt_fixture_runtime(
                &installation,
                &inputs.home,
                &fixture,
                workspace,
                &common,
                (workspace == &linked).then_some(source.as_path()),
                &settings,
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn check_srt_fixture_runtime(
    installation: &SrtInstallation,
    home: &Path,
    fixture: &Path,
    workspace: &Path,
    common: &Path,
    late_worktree_source: Option<&Path>,
    settings: &[u8],
) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let document: Value = serde_json::from_slice(settings)?;
    let paths = document["filesystem"]["denyWrite"]
        .as_array()
        .context("no write policy entries")?
        .iter()
        .filter(|entry| entry["literal"] == true)
        .map(|entry| entry["path"].as_str().context("no literal path"))
        .collect::<Result<Vec<_>>>()?;
    assert!(
        paths
            .iter()
            .all(|path| Path::new(path).starts_with(fixture)),
        "fixture runtime path is outside the temporary directory"
    );
    let config = fixture.join("runtime-settings.json");
    fs::write(&config, settings)?;
    let cli = installation
        .root
        .join("node_modules/@anthropic-ai/sandbox-runtime/dist/cli.js");
    let mut child = tokio::process::Command::new(&installation.node)
        .arg(cli)
        .arg("--settings")
        .arg(config)
        .args(["--", "/bin/sh", "-eu", "-c"])
        .arg(
            r#"
refused() {
    if message=$("$@" 2>&1); then
        echo "fixture operation unexpectedly succeeded: $1" >&2
        exit 1
    fi
    case "$message" in
        *"Operation not permitted"*|*"Permission denied"*) ;;
        *) printf '%s\n' "$message" >&2; exit 1 ;;
    esac
}
common=$1
shift
echo ready
IFS= read -r late
/usr/bin/touch "$common/fixture-writable"
/bin/mv "$common/fixture-writable" "$common/fixture-renamed"
/bin/rm "$common/fixture-renamed"
/usr/bin/touch "$common/fixture-writable"
for entry do
    refused /usr/bin/touch "$entry"
done
refused /bin/mv -f "$common/fixture-writable" "$common/config"
refused /bin/rm "$common/config"
if [ -z "$late" ]; then
    /bin/mkdir fixture-directory
    /bin/mv fixture-directory fixture-directory-renamed
    /bin/rmdir fixture-directory-renamed
fi
refused /bin/mv "$common" "$common.fixture-relocated"
if [ -n "$late" ]; then
    /usr/bin/touch "$late/fixture-writable"
    for name in config.worktree commondir gitdir; do
        refused /usr/bin/touch "$late/$name"
    done
fi
/usr/bin/git -c core.hooksPath=/dev/null commit --allow-empty -qm 'fixture commit'
echo checked
"#,
        )
        .arg("fixture")
        .arg(common)
        .args(paths)
        .current_dir(workspace)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TMPDIR", "/tmp")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut output = BufReader::new(child.stdout.take().context("fixture runtime stdout")?);
        let mut line = String::new();
        output.read_line(&mut line).await?;
        assert_eq!(line.trim(), "ready", "fixture runtime did not start");
        let late_dir = if let Some(source) = late_worktree_source {
            let late = fixture.join("later-worktree");
            git(
                source,
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "worktree",
                    "add",
                    "--detach",
                    late.to_str().context("future fixture path")?,
                ],
            )?;
            let dir = git(&late, &["rev-parse", "--absolute-git-dir"])?;
            assert!(Path::new(dir.trim_end()).starts_with(common.join("worktrees")));
            dir
        } else {
            String::new()
        };
        let mut input = child.stdin.take().context("fixture runtime stdin")?;
        input
            .write_all(format!("{}\n", late_dir.trim_end()).as_bytes())
            .await?;
        drop(input);
        line.clear();
        output.read_line(&mut line).await?;
        assert_eq!(
            line.trim(),
            "checked",
            "fixture runtime checks did not finish"
        );
        assert!(child.wait().await?.success(), "fixture runtime failed");
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    Ok(())
}

#[test]
fn srt_canonical_break_glass_paths_are_denied_without_authorities() -> Result<()> {
    let corpus = srt_corpus()?;
    let case = srt_entries(&corpus, "cases")?
        .iter()
        .find(|case| srt_case_on_host(case))
        .context("no host corpus case")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(root.path())?;
    tree.materialize(&case["inputs"])?;
    let mut inputs = srt_policy_inputs(&tree, &case["inputs"])?;
    // The renderer omits write denies for paths no grant can write, so the read
    // denial is the observable contract here. The shared write-deny builder is
    // covered by srt_gobby_home_override_denies_bound_and_canonical_break_glass_paths.
    inputs.gobby_home = inputs.home.join(".npm/_logs/runtime-home");
    inputs.credential_authority_roots.clear();
    // The canonical pair sits beside the passwd account's bootstrap, never under HOME.
    let canonical_home = inputs
        .operator_bootstrap
        .as_deref()
        .and_then(Path::parent)
        .context("the corpus pins an operator bootstrap")?
        .to_path_buf();
    let actual: Value = serde_json::from_slice(&resolve_srt_policy(&inputs)?.settings)?;
    let paths = actual["filesystem"]["denyRead"]
        .as_array()
        .context("credential deny paths")?;
    for name in ["break_glass", ".break_glass-staging"] {
        assert!(
            paths.contains(&json!(canonical_home.join(name))),
            "denyRead: missing {}",
            canonical_home.join(name).display()
        );
    }
    Ok(())
}

#[test]
fn srt_trusted_credential_authority_grants_are_refused() -> Result<()> {
    let corpus = srt_corpus()?;
    let case = srt_entries(&corpus, "cases")?
        .iter()
        .find(|case| srt_case_on_host(case))
        .context("no host corpus case")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(root.path())?;
    tree.materialize(&case["inputs"])?;
    for authority in [
        "bound-authority/startup.yaml",
        "canonical-authority/startup.yaml",
    ] {
        for write in [false, true] {
            let mut inputs = srt_policy_inputs(&tree, &case["inputs"])?;
            let path = root.path().join(authority);
            inputs.credential_authority_roots = vec![path.clone()];
            let grants = if write {
                &mut inputs.sandbox.extra_write_paths
            } else {
                &mut inputs.sandbox.extra_read_paths
            };
            grants.push(path.to_string_lossy().into_owned());
            let error = resolve_srt_policy(&inputs)
                .err()
                .context("an explicit credential authority grant must be refused")?;
            assert!(
                error
                    .to_string()
                    .contains("sandbox allow path contains sensitive root")
            );
        }
    }
    Ok(())
}

#[test]
fn srt_runtime_rechecks_authorities_after_early_external_validation() -> Result<()> {
    use gobby_daemon::nodes::agents::sandbox::external_roots::validate_external_write_roots;

    let corpus = srt_corpus()?;
    let case = srt_entries(&corpus, "cases")?
        .iter()
        .find(|case| srt_case_on_host(case))
        .context("no host corpus case")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(root.path())?;
    tree.materialize(&case["inputs"])?;
    let mut inputs = srt_policy_inputs(&tree, &case["inputs"])?;
    let authority = root.path().join("synthetic-authority");
    fs::create_dir_all(&authority)?;
    let authority_text = authority.to_string_lossy().into_owned();
    validate_external_write_roots(
        std::slice::from_ref(&authority_text),
        &inputs.gobby_home,
        &inputs.home,
        &inputs.env,
        &[],
        inputs.operator_bootstrap.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    inputs.credential_authority_roots = vec![authority.clone()];
    let installation = SrtInstallation {
        runner: authority.join("runner.mjs"),
        node: tree.path("bin").join("node"),
        root: authority,
    };
    // This root is appended after policy compilation, so only the final runtime
    // check can reject the credential grant before preflight launches anything.
    let error = prepare_launch_with(&inputs, &root.path().join("absent-prompt"), &installation)
        .err()
        .context("the final runtime check must refuse the authority")?;
    assert!(
        error
            .to_string()
            .contains("sandbox allow path contains sensitive root")
    );

    // An early accepted write grant also cannot pass the compiled policy check.
    inputs.sandbox.extra_write_paths.push(authority_text);
    let error = resolve_srt_policy(&inputs)
        .err()
        .context("the write grant must be refused")?;
    assert!(
        error
            .to_string()
            .contains("sandbox allow path contains sensitive root")
    );
    Ok(())
}

#[test]
fn srt_settings_match_python_corpus() -> Result<()> {
    let corpus = srt_corpus()?;
    let cases = srt_entries(&corpus, "cases")?;
    assert!(!cases.is_empty(), "the corpus records no cases");
    let fixture = Path::new(SRT_FIXTURE_CHECKOUT);
    assert_eq!(
        corpus["path_digests"],
        json!({
            "fixture_checkout": SRT_FIXTURE_CHECKOUT,
            "checkout_component": checkout_component(fixture),
            "gcode_runtime_digest": gcode_runtime_digest(fixture),
        }),
        "the path hashes differ from the Python oracle's"
    );

    let root = tempfile::tempdir()?;
    for case in cases {
        if !srt_case_on_host(case) {
            continue;
        }
        let name = srt_text(case, "name")?;
        let tree = SrtTree::new(&root.path().join(&name))?;
        tree.materialize(&case["inputs"])?;
        let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &case["inputs"])?)?;
        let actual = srt_portable_settings(&tree, &corpus, &policy.settings)?;
        let expected = srt_expected_settings(&tree, &corpus, &case["expected"]["settings"])?;
        if actual != expected {
            let index = actual
                .chars()
                .zip(expected.chars())
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| actual.chars().count().min(expected.chars().count()));
            let start = index.saturating_sub(40);
            anyhow::bail!(
                "{name}: sandbox settings differ at character {index}: actual {:?}, expected {:?}",
                actual.chars().skip(start).take(120).collect::<String>(),
                expected.chars().skip(start).take(120).collect::<String>()
            );
        }
        let expected = tree.fill(&case["expected"]);
        let mut expected_env =
            serde_json::from_value::<BTreeMap<String, String>>(expected["env"].clone())?;
        if let Some(native_dir) =
            std::env::var_os("GOBBY_NATIVE_BIN_DIR").filter(|dir| !dir.is_empty())
        {
            let managed_bin = tree.path("home").join(".gobby/bin");
            let path = expected_env.get_mut("PATH").context("corpus PATH")?;
            let suffix = path
                .strip_prefix(managed_bin.to_string_lossy().as_ref())
                .context("corpus PATH must start with the managed binary directory")?;
            *path = format!("{}{suffix}", native_dir.to_string_lossy());
        }
        assert_eq!(policy.env, expected_env, "{name}: run environment");
    }
    Ok(())
}

#[test]
fn srt_spawn_time_grants() -> Result<()> {
    let corpus = srt_corpus()?;
    let root = tempfile::tempdir()?;

    // The payload's domains and capabilities pass through; registries are forced on.
    let mut inputs = srt_case_inputs(&corpus, "claude-srt-empty")?;
    inputs["sandbox"] = json!({
        "enabled": true,
        "backend": "srt",
        "mode": "permissive",
        "allow_network": true,
        "extra_read_paths": [],
        "extra_write_paths": [],
        "extra_deny_read_paths": [],
        "extra_deny_write_paths": [],
        "allowed_domains": ["crates.io", "example.com"],
        "denied_domains": ["evil.example"],
        "allow_git_network": true,
        "allow_package_registries": false,
        "allow_unix_sockets": ["/var/run/example.sock"],
    });
    let tree = SrtTree::new(&root.path().join("payload"))?;
    tree.materialize(&inputs)?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
    assert_eq!(policy.sandbox.allowed_domains, ["crates.io", "example.com"]);
    assert_eq!(policy.sandbox.denied_domains, ["evil.example"]);
    assert!(policy.sandbox.allow_network);
    assert!(policy.sandbox.allow_git_network);
    assert_eq!(policy.sandbox.allow_unix_sockets, ["/var/run/example.sock"]);
    assert!(
        policy.sandbox.allow_package_registries,
        "every srt run gets package registries"
    );

    // Cache variables, CARGO_HOME, CARGO_TARGET_DIR and the hook inbox are writable.
    let grants = &policy.sandbox.extra_write_paths;
    let run_cache = tree.path("run_root").join("cache");
    for (key, value) in &policy.env {
        if Path::new(value).starts_with(&run_cache)
            || key == "CARGO_HOME"
            || key == "CARGO_TARGET_DIR"
        {
            assert!(
                srt_covered(grants, Path::new(value)),
                "{key}={value} is not writable"
            );
        }
    }
    let inbox = tree.path("home").join(".gobby/hooks/inbox");
    assert!(
        srt_covered(grants, &inbox),
        "the hook inbox is not writable"
    );
    assert!(
        !grants.iter().any(|grant| grant.ends_with(".nextest")),
        "the nextest store is granted without a declaration"
    );

    // The nextest store is granted only when the source checkout declares it.
    let lane = srt_case_inputs(&corpus, "claude-nextest-lane")?;
    let tree = SrtTree::new(&root.path().join("nextest"))?;
    tree.materialize(&lane)?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &lane)?)?;
    let store = fs::canonicalize(tree.path("main"))?.join(".nextest");
    assert!(
        policy
            .sandbox
            .extra_write_paths
            .iter()
            .any(|grant| Path::new(grant) == store),
        "a declared nextest store is granted: {store:?}"
    );
    Ok(())
}

#[test]
fn srt_run_refuses_shared_cargo_grants() -> Result<()> {
    // The shared Cargo home and the shared per-checkout target are what unsandboxed builds
    // execute from, so a sandboxed run must not be granted write access to either.
    let corpus = srt_corpus()?;
    let root = tempfile::tempdir()?;
    let inputs = srt_case_inputs(&corpus, "claude-srt-empty")?;
    let tree = SrtTree::new(&root.path().join("shared-cargo"))?;
    tree.materialize(&inputs)?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
    let grants = &policy.sandbox.extra_write_paths;
    let shared_home = tree.path("gobby_home").join("cache").join("cargo-home");
    assert!(
        !grants.iter().any(|grant| Path::new(grant) == shared_home),
        "the shared Cargo home is writable: {shared_home:?} in {grants:?}"
    );
    assert!(
        !grants.iter().any(|grant| grant.contains("cargo-target-v2")),
        "a shared per-checkout Cargo target is writable: {grants:?}"
    );
    let own_home = tree
        .path("gobby_home")
        .join("cache")
        .join("sandbox")
        .join("cargo-home");
    assert!(
        srt_covered(grants, &own_home),
        "the run's own Cargo home is not writable: {own_home:?}"
    );
    Ok(())
}

#[test]
fn srt_run_refuses_relative_cargo_grants() -> Result<()> {
    // A relative CARGO_HOME names a path under the seat's working directory. The superseded
    // set must anchor it where the grants are anchored, so the run keeps no grant on it.
    let corpus = srt_corpus()?;
    let root = tempfile::tempdir()?;
    let mut inputs = srt_case_inputs(&corpus, "claude-srt-empty")?;
    inputs["env"]["CARGO_HOME"] = Value::String("relative-cargo-cache".into());
    let tree = SrtTree::new(&root.path().join("relative-cargo"))?;
    tree.materialize(&inputs)?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
    let grants = &policy.sandbox.extra_write_paths;
    let relative_home = tree.path("workspace").join("relative-cargo-cache");
    let workspace = tree.path("workspace");
    assert!(
        !grants.iter().any(|grant| {
            let grant = Path::new(grant);
            let anchored = if grant.is_absolute() {
                grant.to_path_buf()
            } else {
                workspace.join(grant)
            };
            anchored == relative_home
        }),
        "the relative Cargo home is writable: {relative_home:?} in {grants:?}"
    );
    Ok(())
}

#[test]
fn srt_agent_workspace_grants_match_python_corpus() -> Result<()> {
    // #25148: a spawned seat writes its own `<definition>/session-<seq>/` folder and
    // its team's `epics/epic-<seq>/` folder under the project's workspace anchor,
    // and nothing wider under `agents_workspaces`.
    let corpus = srt_corpus()?;
    let inputs = srt_case_inputs(&corpus, "claude-agent-workspace")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(&root.path().join("agent-workspace"))?;
    tree.materialize(&inputs)?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;

    let workspaces = tree.path("gobby_home").join("agents_workspaces");
    let settings: Value = serde_json::from_slice(&policy.settings)?;
    assert!(
        settings["filesystem"]["denyRead"]
            .as_array()
            .context("denyRead")?
            .contains(&json!(workspaces))
    );
    let anchor = workspaces.join(srt_text(&inputs, "project_name")?);
    let own = anchor.join(srt_text(&inputs, "definition")?).join(format!(
        "session-{}",
        inputs["session_seq"].as_u64().context("session_seq")?
    ));
    let epic = anchor.join("epics").join(format!(
        "epic-{}",
        inputs["epic_seq"].as_u64().context("epic_seq")?
    ));
    let grants = &policy.sandbox.extra_write_paths;
    assert!(
        srt_covered(grants, &own),
        "the seat's own folder is writable: {own:?} in {grants:?}"
    );
    assert!(
        srt_covered(grants, &epic),
        "the bound epic folder is writable: {epic:?} in {grants:?}"
    );
    let own_parent = own.parent().context("own folder parent")?;
    let epic_parent = epic.parent().context("epic folder parent")?;
    for wider in [
        workspaces.as_path(),
        anchor.as_path(),
        own_parent,
        epic_parent,
    ] {
        assert!(
            !srt_covered(grants, wider),
            "{wider:?} must stay unwritable: {grants:?}"
        );
    }
    Ok(())
}

#[test]
fn srt_policy_refuses_sensitive_grants() -> Result<()> {
    let corpus = srt_corpus()?;
    let refusals = srt_entries(&corpus, "refusals")?;
    assert!(!refusals.is_empty(), "the corpus records no refusals");
    let root = tempfile::tempdir()?;
    for refusal in refusals {
        let name = srt_text(refusal, "name")?;
        let tree = SrtTree::new(&root.path().join(&name))?;
        tree.materialize(&refusal["inputs"])?;
        let error = resolve_srt_policy(&srt_policy_inputs(&tree, &refusal["inputs"])?).expect_err(
            &format!("{name}: a grant under a sensitive or credential root is refused"),
        );
        assert_eq!(
            error.to_string(),
            tree.fill_text(&srt_text(refusal, "error")?),
            "{name}: refusal message"
        );
    }
    Ok(())
}

/// Poll until `path` is a directory, giving up after `within`. Returns whether it appeared.
fn wait_for_dir(path: &Path, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while !path.is_dir() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Build a case that asks for the pre-commit prewarm, with an operator store
/// and optionally a pre-commit config in the workspace.
fn srt_prewarm_case(
    root: &Path,
    name: &str,
    base: &Value,
    flag: bool,
    config: bool,
) -> Result<(SrtTree, Value)> {
    let tree = SrtTree::new(&root.join(name))?;
    let operator = tree.path("home").join("operator-pre-commit");
    let mut inputs = base.clone();
    inputs["prewarm_pre_commit_store"] = json!(flag);
    inputs["env"]["PRE_COMMIT_HOME"] = json!(operator.display().to_string());
    tree.materialize(&inputs)?;
    fs::create_dir_all(&operator)?;
    fs::write(operator.join("operator-marker"), "operator")?;
    if config {
        fs::write(
            tree.path("workspace").join(".pre-commit-config.yaml"),
            "repos: []\n",
        )?;
    }
    Ok((tree, inputs))
}

#[test]
fn pre_commit_store_prewarm() -> Result<()> {
    let corpus = srt_corpus()?;
    let base = srt_case_inputs(&corpus, "claude-srt-empty")?;
    let root = tempfile::tempdir()?;

    // A spare under the managed root is consumed into the run's store.
    let (tree, inputs) = srt_prewarm_case(root.path(), "spare", &base, true, true)?;
    let spare = tree
        .path("gobby_home")
        .join("runtime/managed-executions/.pre-commit-store-spare");
    fs::create_dir_all(&spare)?;
    fs::write(spare.join("spare-marker"), "spare")?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
    let store = PathBuf::from(&policy.env["XDG_CACHE_HOME"]).join("pre-commit");
    assert!(
        store.join("spare-marker").is_file(),
        "the spare fills the run's store"
    );
    assert!(!store.join("operator-marker").exists());
    // Production refills the spare in the background, so the consumed path may
    // come back. Wait a bounded time for the refill; a spare that never returns fails.
    assert!(
        wait_for_dir(&spare, Duration::from_secs(10)),
        "the consumed spare never refilled within 10s"
    );

    // Without a spare, the operator store is cloned into the run.
    let (tree, inputs) = srt_prewarm_case(root.path(), "clone", &base, true, true)?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
    let store = PathBuf::from(&policy.env["XDG_CACHE_HOME"]).join("pre-commit");
    assert!(
        store.join("operator-marker").is_file(),
        "the operator store is cloned"
    );

    // A failed clone only warns: the run still resolves and gets no store.
    let (tree, inputs) = srt_prewarm_case(root.path(), "failed-clone", &base, true, true)?;
    let unreadable = tree
        .path("home")
        .join("operator-pre-commit/operator-marker");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
    let store = PathBuf::from(&policy.env["XDG_CACHE_HOME"]).join("pre-commit");
    assert!(!store.exists(), "a failed clone leaves no partial store");

    // Without the flag, or without the config, nothing is copied.
    for (name, flag, config) in [("flag-off", false, true), ("no-config", true, false)] {
        let (tree, inputs) = srt_prewarm_case(root.path(), name, &base, flag, config)?;
        let policy = resolve_srt_policy(&srt_policy_inputs(&tree, &inputs)?)?;
        let store = PathBuf::from(&policy.env["XDG_CACHE_HOME"]).join("pre-commit");
        assert!(!store.exists(), "{name}: nothing is copied");
    }
    Ok(())
}

// SRT launch chokepoint (plan 2.5, task #24374). Each test drives `prepare_launch_with`
// or `prepare_launch` on a materialized tree. `chokepoint_fixture` supplies the inputs.

/// Corpus case whose sandbox is enabled srt. Every chokepoint test starts from it.
const SRT_CHOKEPOINT_CASE: &str = "claude-srt-empty";

/// One field of the Python `SRT_RELEASE` pin, read from the source that declares it.
fn python_srt_release_field(field: &str) -> String {
    let source = include_str!("../../../src/gobby/utils/dependency_requirements.py");
    let block = source
        .split("SRT_RELEASE = SrtRelease(")
        .nth(1)
        .and_then(|rest| rest.split("\n)\n").next())
        .expect("SRT_RELEASE declaration");
    let marker = format!("{field}=\"");
    let start = block.find(&marker).expect("field in SRT_RELEASE") + marker.len();
    let value = &block[start..];
    value[..value.find('"').expect("closing quote")].to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn file_mode(path: &Path) -> Result<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o777)
}

/// A fresh tree with the corpus case's sandbox and the provider bound to its fake binary.
/// The platform is `darwin`; `edit` applies the test's own overrides.
fn chokepoint_fixture(
    case_dir: &Path,
    provider: &str,
    edit: impl FnOnce(&mut PolicyInputs),
) -> Result<(SrtTree, PolicyInputs)> {
    let corpus = srt_corpus()?;
    let case = srt_case_inputs(&corpus, SRT_CHOKEPOINT_CASE)?;
    let mut tree = SrtTree::new(case_dir)?;
    tree.materialize(&case)?;
    let mut inputs = srt_policy_inputs(&tree, &case)?;
    inputs.provider = provider.to_string();
    inputs.provider_executable = Some(tree.path("bin").join(provider));
    inputs.platform = "darwin".to_string();
    // The monitor socket goes in a short directory beside the case root. The shared /tmp
    // root is denied to seats, and macOS caps a unix socket path at 103 bytes. The
    // parent is canonical because the launch resolves it (macOS /var is /private/var).
    let monitor_socket = fs::canonicalize(
        case_dir
            .parent()
            .context("the case directory has no parent")?,
    )?
    .join("m");
    let socket_name = format!("v-{}", &python_srt_release_field("runner_sha256")[..12]);
    anyhow::ensure!(
        monitor_socket.join(&socket_name).as_os_str().len() < 104,
        "the monitor socket path {} is too long for a unix socket",
        monitor_socket.display()
    );
    let monitor_socket = monitor_socket.display().to_string();
    tree.layout.insert("monitor_socket", monitor_socket.clone());
    inputs
        .env
        .insert("GOBBY_SRT_SOCKET_DIR".to_string(), monitor_socket);
    edit(&mut inputs);
    Ok((tree, inputs))
}

fn chokepoint_prompt(tree: &SrtTree) -> Result<PathBuf> {
    let prompt = tree.path("tmp").join("prompt.md");
    fs::write(&prompt, "prompt\n")?;
    Ok(prompt)
}

/// A `node` stand-in. `body` runs after the shebang, so each test picks the outcome of
/// `--preflight`, `--recover` and `--monitor`.
fn fake_node(tree: &SrtTree, body: &str) -> Result<PathBuf> {
    let node = tree.path("bin").join("node");
    fs::write(&node, format!("#!/bin/sh\n{body}"))?;
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755))?;
    Ok(node)
}

/// The probe server a fake `--monitor` execs. It binds the socket, reports `ready` on the
/// readiness fd, and answers each probe with the pinned runner digest.
const MONITOR_SERVER: &str = r#"import json, os, socket, sys
server = socket.socket(socket.AF_UNIX)
server.bind(sys.argv[1])
server.listen(8)
os.write(int(sys.argv[2]), b"ready\n")
while True:
    conn, _ = server.accept()
    conn.makefile("rb").readline()
    conn.sendall((json.dumps({"ready": True, "identity": sys.argv[3]}) + "\n").encode())
    conn.close()
"#;

/// The fake monitor's pid file, beside its socket directory so one guard covers every
/// fixture that shares that directory.
fn monitor_pidfile(tree: &SrtTree) -> PathBuf {
    tree.path("monitor_socket").with_extension("pid")
}

/// A `node` stand-in for darwin launches, which start the shared monitor before preflight.
/// `--monitor` records its pid and execs the probe server; every other mode runs `body`.
fn monitor_node(tree: &SrtTree, body: &str) -> Result<PathBuf> {
    fake_node(
        tree,
        &format!(
            r#"shift
case "$1" in
  --monitor)
    echo $$ > '{pidfile}'
    exec /usr/bin/python3 -c '{server}' "$2" "$3" '{identity}' ;;
  *)
{body}    ;;
esac
"#,
            pidfile = monitor_pidfile(tree).display(),
            server = MONITOR_SERVER,
            identity = python_srt_release_field("runner_sha256"),
            body = body,
        ),
    )
}

/// The installation a verified `gobby install` hands the chokepoint, running `node`.
fn srt_installation(tree: &SrtTree, node: PathBuf) -> SrtInstallation {
    let root = tree
        .path("gobby_home")
        .join("tools/srt")
        .join(python_srt_release_field("version"));
    SrtInstallation {
        runner: root.join("runner.mjs"),
        root,
        node,
    }
}

/// Stops the monitor a test started, even when an assertion fails first. The fake node
/// records its listener's pid in `pidfile`, so cleanup never lists processes.
struct StopMonitor(PathBuf);

impl Drop for StopMonitor {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(&self.0) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

#[test]
fn srt_version_matches_python_pin() {
    assert_eq!(
        SRT_VERSION,
        python_srt_release_field("version"),
        "the Rust SRT pin drifted from SRT_RELEASE"
    );
}

#[test]
fn chokepoint_wraps_once() -> Result<()> {
    let root = tempfile::tempdir()?;

    // A disabled or provider-native sandbox is refused before any file is written.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("refused"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = fake_node(&tree, "exit 0\n")?;
    let installation = srt_installation(&tree, node);
    let mut disabled = inputs.clone();
    disabled.sandbox.enabled = false;
    let refused = prepare_launch_with(&disabled, &prompt, &installation)
        .expect_err("a disabled sandbox must not launch");
    assert_eq!(
        refused.to_string(),
        "spawn_agent requires managed SRT (enabled=False, backend=srt)"
    );
    let mut native = inputs.clone();
    native.sandbox.backend = SandboxBackend::ProviderNative;
    let refused = prepare_launch_with(&native, &prompt, &installation)
        .expect_err("a provider-native sandbox must not launch");
    assert_eq!(
        refused.to_string(),
        "spawn_agent requires managed SRT (enabled=True, backend=provider-native)"
    );
    assert!(
        !tree.path("run_root").exists(),
        "a refused launch wrote its run root"
    );

    // A verified install wraps the provider argv once, with both policy files private.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("wrapped"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let installation = srt_installation(&tree, node.clone());
    let launch = prepare_launch_with(&inputs, &prompt, &installation)?;
    let settings = tree.path("run_root").join("assets/settings.json");
    let violations = tree.path("run_root").join("logs/violations.jsonl");
    assert_eq!(file_mode(&settings)?, 0o600, "settings.json is not private");
    assert_eq!(
        launch.policy_hash,
        format!("{:x}", Sha256::digest(fs::read(&settings)?)),
        "the launch hash must describe the exact effective policy written to disk"
    );
    assert_eq!(
        file_mode(&violations)?,
        0o600,
        "violations.jsonl is not private"
    );
    assert_eq!(
        launch.wrap(&["claude".to_string(), "--print".to_string()]),
        [
            node.display().to_string(),
            installation.runner.display().to_string(),
            "--settings".to_string(),
            settings.display().to_string(),
            "--violations".to_string(),
            violations.display().to_string(),
            "--".to_string(),
            tree.path("bin").join("claude").display().to_string(),
            "--print".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn chokepoint_refuses_unverified_install() -> Result<()> {
    let root = tempfile::tempdir()?;
    let version = python_srt_release_field("version");

    // No install under gobby_home: the launch is refused before anything runs.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("missing"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let missing = prepare_launch(&inputs, &prompt).expect_err("no install must refuse the launch");
    assert!(
        missing.to_string().contains(&format!(
            "managed SRT {version} is missing or invalid; rerun `gobby install`"
        )),
        "{missing}"
    );

    // Content that drifts from the install manifest refuses the content check.
    let content = root.path().join("content");
    fs::create_dir_all(content.join("node_modules/pkg"))?;
    fs::write(content.join("runner.mjs"), "runner\n")?;
    fs::write(content.join("package-lock.json"), "{}\n")?;
    fs::write(
        content.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )?;
    let manifest: BTreeMap<String, String> = [
        ("runner.mjs", sha256_hex(b"runner\n")),
        ("package-lock.json", sha256_hex(b"{}\n")),
        (
            "node_modules/pkg/index.js",
            sha256_hex(b"module.exports = 1;\n"),
        ),
    ]
    .into_iter()
    .map(|(name, sha)| (name.to_string(), sha))
    .collect();
    verify_srt_content(&content, &manifest)?;
    fs::write(
        content.join("node_modules/pkg/index.js"),
        "module.exports = 2;\n",
    )?;
    let drift = verify_srt_content(&content, &manifest).expect_err("drifted content must refuse");
    assert!(
        drift
            .to_string()
            .contains("managed SRT content manifest mismatch"),
        "{drift}"
    );

    // A managed node that fails `--preflight` refuses the launch with its stderr.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("preflight"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "echo broken >&2\nexit 3\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let failed = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))
        .expect_err("a failed preflight must refuse the launch");
    assert!(
        failed
            .to_string()
            .contains("managed SRT preflight failed: broken"),
        "{failed}"
    );

    // `allow_network` is never accepted on srt.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("network"), "claude", |inputs| {
        inputs.sandbox.allow_network = true;
    })?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = fake_node(&tree, "exit 0\n")?;
    let network = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))
        .expect_err("allow_network on srt must refuse the launch");
    assert!(
        network
            .to_string()
            .contains("SRT does not accept unrestricted network access"),
        "{network}"
    );
    Ok(())
}

#[test]
fn chokepoint_grok_home() -> Result<()> {
    let root = tempfile::tempdir()?;

    // Grok gets a private GROK_HOME inside the run, writable and with protected denies.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("grok"), "grok", |_| {})?;
    fs::create_dir_all(tree.path("home").join(".grok"))?;
    fs::write(tree.path("home").join(".grok/config.toml"), "")?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    let grok_home = PathBuf::from(
        launch
            .env
            .get("GROK_HOME")
            .context("GROK_HOME is not set")?,
    );
    assert!(
        grok_home.starts_with(tree.path("run_root")),
        "GROK_HOME {} is outside the run",
        grok_home.display()
    );
    assert!(grok_home.is_dir(), "the private GROK_HOME was not created");
    // The managed home sits under the run cache, which is the writable grant covering it.
    // The Grok runtime grants cover only the source home (grok_sandbox_home.py,
    // runtime_write_paths; tests/agents/test_grok_sandbox_home.py pins that).
    let cache = tree.path("run_root").join("cache");
    assert!(
        grok_home.starts_with(&cache) && launch.write_paths.contains(&cache),
        "GROK_HOME is not writable through the run cache"
    );
    assert!(
        !launch
            .write_paths
            .iter()
            .any(|path| path != &cache && cache.starts_with(path)),
        "a grant broader than the run cache covers GROK_HOME"
    );
    assert!(
        launch
            .deny_paths
            .iter()
            .any(|path| path.starts_with(&grok_home)),
        "GROK_HOME has no protected deny paths"
    );

    // Linux SRT cannot persist Grok's auth refresh, so grok is refused there.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("grok-linux"), "grok", |inputs| {
        inputs.platform = "linux".to_string();
    })?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = fake_node(&tree, "exit 0\n")?;
    let refused = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))
        .expect_err("grok on Linux SRT must refuse the launch");
    assert!(
        refused
            .to_string()
            .contains("Linux SRT cannot safely persist Grok auth refresh"),
        "{refused}"
    );
    Ok(())
}

/// Removes the short run tmp a launch registered under its run root.
#[cfg(target_os = "macos")]
struct ShortRunTmp(PathBuf);

#[cfg(target_os = "macos")]
impl Drop for ShortRunTmp {
    fn drop(&mut self) {
        if let Ok(path) = fs::read_to_string(&self.0) {
            // Only an empty folder goes, so a wrong registration cannot remove anything else.
            let _ = fs::remove_dir(path);
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_reports_only_a_granted_socket_root() -> Result<()> {
    let root = tempfile::tempdir()?;
    for (name, granted) in [("no", false), ("yes", true)] {
        // Each case has its own parent folder, which also holds its monitor socket.
        let case_dir = root.path().join(name).join("case");
        let (tree, inputs) = chokepoint_fixture(&case_dir, "claude", |inputs| {
            inputs.allow_run_unix_sockets = granted;
        })?;
        let prompt = chokepoint_prompt(&tree)?;
        let node = monitor_node(&tree, "exit 0\n")?;
        let _monitor = StopMonitor(monitor_pidfile(&tree));
        let _short_tmp = ShortRunTmp(tree.path("run_root").join("tmp-path"));

        let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;

        let tmp = launch.env.get("TMPDIR").context("TMPDIR is not set")?;
        assert_eq!(launch.run_socket_root.as_ref(), granted.then_some(tmp));
        assert_eq!(
            Path::new(tmp).starts_with(tree.path("run_root")),
            !granted,
            "{name}: {tmp}"
        );
        assert!(launch.write_paths.contains(&PathBuf::from(tmp)), "{name}");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_droid_ps_shim() -> Result<()> {
    let root = tempfile::tempdir()?;

    // Droid gets a signed copy of /bin/ps first on PATH and in the read paths.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("droid"), "droid", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    // The shim directory is keyed by the wrapper and the system binary (ps_shim.rs).
    let ps = fs::read("/bin/ps")?;
    let mut keyed = include_bytes!("../src/nodes/agents/sandbox/ps_shim_wrapper.sh").to_vec();
    keyed.extend_from_slice(&ps);
    let shim_dir = tree
        .path("gobby_home")
        .join("runtime/droid-ps-shim")
        .join(sha256_hex(&keyed));
    let shim = shim_dir.join("ps");
    let real = shim_dir.join("bin").join("ps");
    // Ad hoc signing rewrites the copy's bytes, so the copy is checked by its signature. The
    // wrapper is a script and runs the copy; the probe runs the wrapper as `ps`.
    assert!(
        Command::new("/usr/bin/codesign")
            .arg("--verify")
            .arg(&real)
            .status()?
            .success(),
        "the shim copy is not validly signed"
    );
    let pid = std::process::id().to_string();
    let output = Command::new(&shim)
        .args(["-o", "ppid=", "-p", pid.as_str()])
        .output()?;
    anyhow::ensure!(output.status.success(), "the shim did not run as ps");
    // SAFETY: getppid cannot fail and takes no pointers.
    let parent = unsafe { libc::getppid() };
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        parent.to_string(),
        "the shim did not report this process's parent"
    );
    // #25368: the wrapper refuses argument listings before the copy runs.
    let listing = Command::new(&shim).arg("aux").output()?;
    anyhow::ensure!(
        !listing.status.success(),
        "the shim listed process arguments"
    );
    assert_eq!(file_mode(&shim)?, 0o755, "the shim is not executable");
    assert!(
        launch.read_paths.contains(&shim_dir),
        "the shim directory is not readable"
    );
    let path = launch.env.get("PATH").context("PATH is not set")?;
    assert!(
        path.starts_with(&format!("{}:", shim_dir.display())),
        "the shim is not first on PATH: {path}"
    );
    // #25368: the prescribed `$GOBBY_PS_SHIM` pins the shim by absolute path, because a login
    // shell can put /bin ahead of the shim on PATH and resolve `ps` to the denied /bin/ps.
    assert_eq!(
        launch.env.get("GOBBY_PS_SHIM"),
        Some(&shim.display().to_string()),
        "GOBBY_PS_SHIM does not pin the shim by absolute path"
    );

    // A shim that cannot be staged only warns: the launch goes on without it.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("droid-no-shim"), "droid", |_| {})?;
    fs::write(tree.path("gobby_home").join("runtime"), "not a directory")?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    let path = launch.env.get("PATH").context("PATH is not set")?;
    assert!(
        !path.contains("droid-ps-shim"),
        "a shim that failed to stage stayed on PATH: {path}"
    );
    assert!(
        !launch
            .read_paths
            .iter()
            .any(|path| path.to_string_lossy().contains("droid-ps-shim")),
        "a shim that failed to stage stayed readable"
    );
    // Without a shim the prescribed form still expands to the PATH-resolved ps (#25368).
    assert_eq!(
        launch.env.get("GOBBY_PS_SHIM").map(String::as_str),
        Some("ps"),
        "GOBBY_PS_SHIM is not the PATH-resolved ps without a shim"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_shared_srt_monitor() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (tree, inputs) = chokepoint_fixture(&root.path().join("monitor"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let log = tree.path("tmp").join("node-calls.log");

    // The fake drops the runner argument and logs the rest. `--monitor` execs the probe
    // server; every other mode exits 0.
    let node = fake_node(
        &tree,
        &format!(
            r#"shift
echo "$*" >> '{log}'
case "$1" in
  --monitor)
    echo $$ > '{pidfile}'
    exec /usr/bin/python3 -c '{server}' "$2" "$3" '{identity}' ;;
  *) exit 0 ;;
esac
"#,
            log = log.display(),
            pidfile = monitor_pidfile(&tree).display(),
            server = MONITOR_SERVER,
            identity = python_srt_release_field("runner_sha256"),
        ),
    )?;
    let socket = tree.path("monitor_socket").join(format!(
        "v-{}",
        &python_srt_release_field("runner_sha256")[..12]
    ));
    let _stop = StopMonitor(monitor_pidfile(&tree));
    let run_key = tree
        .path("run_root")
        .file_name()
        .context("the run root has no name")?
        .to_string_lossy()
        .into_owned();
    // A leftover backlog makes the launch recover before the monitor starts.
    fs::create_dir_all(tree.path("monitor_socket"))?;
    fs::write(
        tree.path("monitor_socket")
            .join(format!("{run_key}.srt-backlog.jsonl")),
        "",
    )?;
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    assert_eq!(
        launch
            .env
            .get("GOBBY_SRT_MONITOR_SOCKET")
            .map(PathBuf::from),
        Some(socket.clone()),
        "the run does not name the version-addressed monitor socket"
    );
    assert_eq!(
        launch.env.get("GOBBY_SRT_RUN_KEY"),
        Some(&run_key),
        "the run does not name its violation key"
    );
    let calls = fs::read_to_string(&log)?;
    let recover = calls
        .lines()
        .position(|line| line.starts_with("--recover "))
        .context("no backlog recovery ran")?;
    let monitor = calls
        .lines()
        .position(|line| line.starts_with(&format!("--monitor {} ", socket.display())))
        .context("the monitor did not start on the version-addressed socket")?;
    assert!(
        recover < monitor,
        "the backlog must be recovered before the monitor starts"
    );
    UnixStream::connect(&socket).context("no live monitor answers on the socket")?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_key_of(run_root: &Path) -> Result<String> {
    Ok(run_root
        .file_name()
        .context("the run root has no name")?
        .to_string_lossy()
        .into_owned())
}

fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes whether the pid names a live process.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_backlog_owned_by_live_monitor_is_a_lockout() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (tree, inputs) = chokepoint_fixture(&root.path().join("live-owner"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let log = tree.path("tmp").join("node-calls.log");
    // Recovery reports a live owner with exit 2. The launch must refuse and start no monitor.
    let node = fake_node(
        &tree,
        &format!(
            r#"shift
echo "$*" >> '{log}'
case "$1" in
  --recover) exit 2 ;;
  *) exit 0 ;;
esac
"#,
            log = log.display(),
        ),
    )?;
    let _stop = StopMonitor(monitor_pidfile(&tree));
    fs::create_dir_all(tree.path("monitor_socket"))?;
    fs::write(
        tree.path("monitor_socket").join(format!(
            "{}.srt-backlog.jsonl",
            run_key_of(&tree.path("run_root"))?
        )),
        "",
    )?;
    let error = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))
        .err()
        .context("a backlog owned by a live monitor must refuse the launch")?;
    assert!(
        error.to_string().contains("owned by a live SRT monitor"),
        "{error}"
    );
    let calls = fs::read_to_string(&log)?;
    assert!(
        calls.lines().any(|line| line.starts_with("--recover ")),
        "recovery did not run"
    );
    assert!(
        !calls.lines().any(|line| line.starts_with("--monitor ")),
        "a monitor started over a live owner"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_never_ready_monitor_is_refused_and_reaped() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (tree, inputs) = chokepoint_fixture(&root.path().join("never-ready"), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    // The monitor never writes `ready` and ignores SIGTERM, so only the SIGKILL fallback
    // reaps it after a failed start.
    let node = fake_node(
        &tree,
        &format!(
            r#"shift
case "$1" in
  --monitor)
    echo $$ > '{pidfile}'
    trap '' TERM
    while :; do sleep 1; done ;;
  *) exit 0 ;;
esac
"#,
            pidfile = monitor_pidfile(&tree).display(),
        ),
    )?;
    let error = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))
        .err()
        .context("a monitor that never answers ready must refuse the launch")?;
    assert!(
        error
            .to_string()
            .contains("Shared SRT monitor startup failed"),
        "{error}"
    );
    let pid: i32 = fs::read_to_string(monitor_pidfile(&tree))?.trim().parse()?;
    assert!(
        !process_alive(pid),
        "the never-ready monitor survived the failed start"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_monitor_restart_helper() -> Result<()> {
    let Some(case_dir) = std::env::var_os("GOBBY_TEST_MONITOR_RESTART_CASE") else {
        return Ok(());
    };
    let phase = std::env::var("GOBBY_TEST_MONITOR_RESTART_PHASE")?;
    let (tree, inputs) = chokepoint_fixture(Path::new(&case_dir), "claude", |_| {})?;
    let prompt = chokepoint_prompt(&tree)?;
    let launch = prepare_launch_with(
        &inputs,
        &prompt,
        &srt_installation(&tree, tree.path("bin").join("node")),
    )?;
    let socket = tree.path("monitor_socket").join(format!(
        "v-{}",
        &python_srt_release_field("runner_sha256")[..12]
    ));
    assert_eq!(
        launch
            .env
            .get("GOBBY_SRT_MONITOR_SOCKET")
            .map(PathBuf::from),
        Some(socket)
    );
    fs::write(
        tree.path("tmp").join(format!("{phase}.pid")),
        std::process::id().to_string(),
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn chokepoint_second_node_reuses_monitor_that_outlived_the_first() -> Result<()> {
    let root = tempfile::tempdir()?;
    let case_dir = root.path().join("reuse");
    let (tree, _) = chokepoint_fixture(&case_dir, "claude", |_| {})?;
    let log = tree.path("tmp").join("node-calls.log");
    fake_node(
        &tree,
        &format!(
            r#"shift
echo "$*" >> '{log}'
case "$1" in
  --monitor)
    echo $$ > '{pidfile}'
    exec /usr/bin/python3 -c '{server}' "$2" "$3" '{identity}' ;;
  *) exit 0 ;;
esac
"#,
            log = log.display(),
            pidfile = monitor_pidfile(&tree).display(),
            server = MONITOR_SERVER,
            identity = python_srt_release_field("runner_sha256"),
        ),
    )?;
    let _stop = StopMonitor(monitor_pidfile(&tree));
    let socket = tree.path("monitor_socket").join(format!(
        "v-{}",
        &python_srt_release_field("runner_sha256")[..12]
    ));
    for phase in ["first", "second"] {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "node_agents::chokepoint_monitor_restart_helper",
                "--nocapture",
            ])
            .env("GOBBY_TEST_MONITOR_RESTART_CASE", &case_dir)
            .env("GOBBY_TEST_MONITOR_RESTART_PHASE", phase)
            .output()?;
        assert!(
            output.status.success(),
            "{phase} launcher failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let launcher: i32 = fs::read_to_string(tree.path("tmp").join(format!("{phase}.pid")))?
            .trim()
            .parse()?;
        assert!(
            !process_alive(launcher),
            "the {phase} launcher did not exit"
        );
        let monitor: i32 = fs::read_to_string(monitor_pidfile(&tree))?.trim().parse()?;
        assert!(
            process_alive(monitor),
            "the monitor did not outlive the {phase} launcher"
        );
        // SAFETY: getsid only inspects the live monitor created by this fixture.
        assert_eq!(
            unsafe { libc::getsid(monitor) },
            monitor,
            "the monitor was not detached"
        );
    }
    let starts = fs::read_to_string(&log)?
        .lines()
        .filter(|line| line.starts_with(&format!("--monitor {} ", socket.display())))
        .count();
    assert_eq!(starts, 1, "the second node started a second monitor");
    UnixStream::connect(&socket).context("the reused monitor does not answer")?;
    Ok(())
}

#[test]
fn chokepoint_codex_shell_snapshot_off() -> Result<()> {
    let root = tempfile::tempdir()?;
    // Each provider's fixture shares the root's monitor socket, so one pid file covers the loop.
    let _monitor = StopMonitor(root.path().join("m").with_extension("pid"));
    for provider in SRT_PROVIDERS {
        let (tree, inputs) = chokepoint_fixture(&root.path().join(provider), provider, |_| {})?;
        let prompt = chokepoint_prompt(&tree)?;
        let node = monitor_node(&tree, "exit 0\n")?;
        let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
        let expected: Vec<String> = if provider == "codex" {
            vec![
                "-c".to_string(),
                "features.shell_snapshot=false".to_string(),
            ]
        } else {
            Vec::new()
        };
        assert_eq!(launch.provider_args, expected, "{provider}: provider_args");
    }
    Ok(())
}

#[test]
fn chokepoint_cargo_ignores_ambient_shell_startup_paths() -> Result<()> {
    let root = tempfile::tempdir()?;
    let ambient = [
        ("BASH_ENV", "/fixture/ambient-bash"),
        ("ZDOTDIR", "/fixture/ambient-zsh"),
        ("GOBBY_CARGO_ORIGINAL_BASH_ENV", "/fixture/original-bash"),
        ("GOBBY_CARGO_ORIGINAL_ZDOTDIR", "/fixture/original-zsh"),
    ];
    let (tree, inputs) = chokepoint_fixture(&root.path().join("cargo"), "claude", |inputs| {
        inputs.env.extend(
            ambient
                .into_iter()
                .map(|(name, path)| (name.to_owned(), path.to_owned())),
        );
    })?;
    let cargo = tree.path("bin").join("cargo");
    fs::write(&cargo, "#!/bin/sh\n")?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    let assets = tree.path("run_root").join("assets");
    let bash = Path::new(launch.env.get("BASH_ENV").context("managed BASH_ENV")?);
    let zsh = Path::new(launch.env.get("ZDOTDIR").context("managed ZDOTDIR")?);
    assert!(bash.starts_with(&assets) && zsh.starts_with(&assets));
    let mut scripts = vec![fs::read_to_string(bash)?];
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        scripts.push(fs::read_to_string(zsh.join(name))?);
    }
    for (name, path) in ambient {
        assert!(
            !launch.env.values().any(|value| value.contains(path)),
            "child environment carries ambient {name}"
        );
        assert!(
            !scripts.iter().any(|script| script.contains(path)),
            "managed shell startup carries ambient {name}"
        );
    }
    Ok(())
}

#[test]
fn chokepoint_cargo_routes_through_run_shim() -> Result<()> {
    let root = tempfile::tempdir()?;

    // A cargo on the launch search path is routed through the run's shim (srt_runtime.py
    // sandbox_cargo_environment): the shim directory leads PATH and execs the bundled runner.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("cargo"), "claude", |_| {})?;
    let cargo = tree.path("bin").join("cargo");
    fs::write(&cargo, "#!/bin/sh\n")?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    let assets = tree.path("run_root").join("assets");
    let shim_dir = assets.join("cargo-bin");
    let path = launch.env.get("PATH").map_or("", String::as_str);
    assert!(
        path.starts_with(&format!("{}:", shim_dir.display())),
        "the run's cargo shim is not first on PATH: {path}"
    );
    assert_eq!(
        file_mode(&shim_dir)?,
        0o700,
        "the shim directory is not private"
    );
    assert_eq!(
        file_mode(&shim_dir.join("cargo"))?,
        0o500,
        "the shim is not read-only and executable"
    );
    let runner = assets.join("cargo-runner.mjs");
    assert_eq!(
        fs::read(&runner)?,
        include_bytes!("../../../src/gobby/agents/sandbox_cargo_runner.mjs"),
        "the runner asset differs from the Python asset"
    );
    assert_eq!(
        file_mode(&runner)?,
        0o400,
        "the runner asset is not read-only"
    );
    Ok(())
}

/// A workspace that vendors libghostty-vt with a manifest pinning no packages.
fn vendor_libghostty_vt(tree: &SrtTree) -> Result<()> {
    let vendored = tree
        .path("workspace")
        .join("crates/gterminal/vendor/libghostty-vt");
    fs::create_dir_all(&vendored)?;
    fs::write(vendored.join("build.zig.zon"), ".{ .dependencies = .{} }\n")?;
    Ok(())
}

/// One extracted package in the fixture home's machine Zig cache (zig_packages.py
/// machine_zig_packages: `~/.cache/zig/p`). Nothing is fetched.
fn machine_zig_package(tree: &SrtTree) -> Result<()> {
    let package = tree.path("home").join(".cache/zig/p/fixture-package");
    fs::create_dir_all(&package)?;
    fs::write(package.join("build.zig"), "")?;
    Ok(())
}

#[test]
fn chokepoint_zig_system_dir_mirrors_machine_packages() -> Result<()> {
    let root = tempfile::tempdir()?;

    // A workspace that vendors libghostty-vt gets the machine packages mirrored into the
    // shared sandbox cache, named by LIBGHOSTTY_VT_ZIG_SYSTEM_DIR (sandbox_policy.py
    // _prepare_zig_system_dir, sandbox_run_environment.py).
    let (tree, inputs) = chokepoint_fixture(&root.path().join("zig"), "claude", |_| {})?;
    vendor_libghostty_vt(&tree)?;
    machine_zig_package(&tree)?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    let system_dir = tree.path("gobby_home").join("cache/sandbox/zig-packages/p");
    assert_eq!(
        launch.env.get("LIBGHOSTTY_VT_ZIG_SYSTEM_DIR"),
        Some(&system_dir.display().to_string()),
        "the run's Zig system directory is not the shared mirror"
    );
    assert!(
        system_dir.join("fixture-package/build.zig").is_file(),
        "the machine package is not mirrored"
    );
    Ok(())
}

#[test]
fn chokepoint_zig_system_dir_absent_without_vendored_tree() -> Result<()> {
    let root = tempfile::tempdir()?;

    // Without a vendored libghostty-vt the variable stays unset, even with a machine cache.
    let (tree, inputs) = chokepoint_fixture(&root.path().join("no-zig"), "claude", |_| {})?;
    machine_zig_package(&tree)?;
    let prompt = chokepoint_prompt(&tree)?;
    let node = monitor_node(&tree, "exit 0\n")?;
    let _monitor = StopMonitor(monitor_pidfile(&tree));
    let launch = prepare_launch_with(&inputs, &prompt, &srt_installation(&tree, node))?;
    assert_eq!(
        launch.env.get("LIBGHOSTTY_VT_ZIG_SYSTEM_DIR"),
        None,
        "a workspace that vendors nothing got a Zig system directory"
    );
    Ok(())
}

#[test]
fn srt_workspace_refuses_unsafe_project_names() -> Result<()> {
    let corpus = srt_corpus()?;
    let inputs = srt_case_inputs(&corpus, "claude-agent-workspace")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(&root.path().join("project-names"))?;
    tree.materialize(&inputs)?;
    let mut policy_inputs = srt_policy_inputs(&tree, &inputs)?;
    for name in [
        "../other",
        "/absolute",
        "a/b",
        "a.git",
        "11111111-1111-4111-8111-111111111111",
    ] {
        policy_inputs.project_name = name.to_owned();
        assert!(
            resolve_srt_policy(&policy_inputs).is_err(),
            "accepted {name}"
        );
    }
    Ok(())
}

#[test]
fn srt_workspace_accepts_system_project_names() -> Result<()> {
    // Project-less sessions register under a system project such as `_personal`, so a
    // leading underscore anchors the workspace like any other registered name.
    let corpus = srt_corpus()?;
    let inputs = srt_case_inputs(&corpus, "claude-agent-workspace")?;
    let root = tempfile::tempdir()?;
    let tree = SrtTree::new(&root.path().join("system-project-names"))?;
    tree.materialize(&inputs)?;
    let mut policy_inputs = srt_policy_inputs(&tree, &inputs)?;
    policy_inputs.project_name = "_personal".to_owned();
    let resolved = resolve_srt_policy(&policy_inputs);
    assert!(
        resolved.is_ok(),
        "refused _personal: {:?}",
        resolved.as_ref().err()
    );
    let policy = resolved?;
    let anchor = tree
        .path("gobby_home")
        .join("agents_workspaces")
        .join("_personal");
    let grants = &policy.sandbox.extra_write_paths;
    assert!(
        grants
            .iter()
            .any(|grant| Path::new(grant).starts_with(&anchor)),
        "no write grant under {anchor:?}: {grants:?}"
    );
    Ok(())
}
