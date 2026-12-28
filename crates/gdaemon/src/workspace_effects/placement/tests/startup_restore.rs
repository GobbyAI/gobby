use std::{process::Stdio, sync::Arc};

use gobby_agents::spawn_occupancy::ReconciledSpawnClaims;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::{
    control::PROTOCOL_VERSION,
    host::{HostInfo, HostOptions, HostSupervisor, PostgresEpochAuthority},
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    task::{JoinHandle, JoinSet},
};

use super::*;
use crate::startup::workspace_occupancy;

#[path = "launch_claims.rs"]
mod launch_claims;

const HOST_EPOCH: &str = "workspace-recovery-fixture";
const HOSTED: Uuid = Uuid::from_u128(80);

fn restored_claims() -> [SpawnClaim; 3] {
    [
        claim(SpawnResource::WorkspacePane(ATTEMPT.pane_id)),
        claim(SpawnResource::Terminal(ATTEMPT.terminal_id)),
        SpawnClaim {
            resource: SpawnResource::Terminal(HOSTED),
            attempt_id: HOSTED,
        },
    ]
}

#[tokio::test]
async fn startup_restores_authenticated_inventory_and_durable_attempt() -> Result<()> {
    let fixture = Fixture::new().await?;
    let recovery = RecoveryHost::new(&fixture).await?;
    let owner = SpawnOccupancy::default();
    let proof = recovery.claims(&fixture.pool).await?;
    let restored = workspace_occupancy::restore(
        &fixture.pool,
        MACHINE,
        &recovery.info,
        &recovery.fence,
        &owner,
        Ok(proof),
    )
    .await;
    assert!(
        restored.is_ok(),
        "matching fenced recovery must restore: {restored:?}"
    );
    assert!(owner.holds_all(&restored_claims())?);
    Ok(())
}

#[tokio::test]
async fn startup_rejects_recovery_proof_from_another_machine_or_epoch() -> Result<()> {
    let fixture = Fixture::new().await?;
    let recovery = RecoveryHost::new(&fixture).await?;
    let mut old_host = recovery.info.clone();
    old_host.epoch = "previous-host".into();
    let stale_fence = WriteFence::new(recovery.fence.token(), recovery.fence.epoch() - 1);
    for (machine, host, fence, reason) in [
        (
            Uuid::from_u128(99),
            &recovery.info,
            &recovery.fence,
            "machine",
        ),
        (MACHINE, &old_host, &recovery.fence, "host epoch"),
        (MACHINE, &recovery.info, &stale_fence, "lease epoch"),
    ] {
        let owner = SpawnOccupancy::default();
        let proof = recovery.claims(&fixture.pool).await?;
        let error =
            workspace_occupancy::restore(&fixture.pool, machine, host, fence, &owner, Ok(proof))
                .await
                .expect_err("proof for another startup identity must be refused");
        assert!(
            error.to_string().contains(reason),
            "expected {reason} refusal, got {error:#}"
        );
        assert!(owner.holds_all(&[]).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn startup_keeps_placement_closed_when_host_recovery_refuses() -> Result<()> {
    let fixture = Fixture::new().await?;
    let recovery = RecoveryHost::new(&fixture).await?;
    let mut changed = recovery.info.clone();
    changed.epoch = "unreconciled-host".into();
    let owner = SpawnOccupancy::default();
    let held = marked_owner()?;
    for target in [&owner, &held] {
        let proof = ReconciledSpawnClaims::recover(
            &fixture.pool,
            &recovery.fence,
            &recovery.supervisor,
            &changed,
        )
        .await;
        assert!(proof.is_err());
        assert!(
            workspace_occupancy::restore(
                &fixture.pool,
                MACHINE,
                &recovery.info,
                &recovery.fence,
                target,
                proof,
            )
            .await
            .is_err()
        );
    }
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id]),
        Err(OccupancyError::Unavailable)
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id]),
        Err(OccupancyError::Unavailable)
    );
    assert!(held.holds_all(&claims(ATTEMPT))?);

    let proof = recovery.claims(&fixture.pool).await?;
    workspace_occupancy::restore(
        &fixture.pool,
        MACHINE,
        &recovery.info,
        &recovery.fence,
        &owner,
        Ok(proof),
    )
    .await?;
    assert!(owner.holds_all(&restored_claims())?);
    Ok(())
}

#[tokio::test]
async fn startup_keeps_both_owner_sets_closed_when_durable_recovery_is_incomplete() -> Result<()> {
    let fixture = Fixture::new().await?;
    let recovery = RecoveryHost::new(&fixture).await?;
    let proof = recovery.claims(&fixture.pool).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET spawn_key = 'workspace:bad:key' WHERE id = $1",
            &[&ATTEMPT.terminal_id],
        )
        .await?;
    let owner = SpawnOccupancy::default();
    let error = workspace_occupancy::restore(
        &fixture.pool,
        MACHINE,
        &recovery.info,
        &recovery.fence,
        &owner,
        Ok(proof),
    )
    .await
    .expect_err("incomplete durable proof must refuse restoration");
    assert!(
        matches!(
            error.downcast_ref::<storage::PlacementError>(),
            Some(storage::PlacementError::Identity)
        ),
        "expected durable identity refusal, got {error:#}"
    );
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id]),
        Err(OccupancyError::Unavailable)
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[HOSTED]),
        Err(OccupancyError::Unavailable)
    );
    Ok(())
}

struct RecoveryHost {
    supervisor: Arc<HostSupervisor>,
    options: HostOptions,
    info: HostInfo,
    fence: WriteFence,
    server: JoinHandle<()>,
    _process: Child,
    _dir: gobby_test_support::signed_bash::LaunchDir,
}

impl RecoveryHost {
    async fn new(fixture: &Fixture) -> Result<Self> {
        fixture.seed_attempt(State::Pending).await?;
        let mut hosted = pending();
        hosted.id = HOSTED;
        hosted.spawn_key = Some(HOSTED.to_string());
        hosted.process =
            Some(json!({"host_terminal_id": "prepared", "pgid": 401, "start_time": 10}));
        let fence = WriteFence::new("workspace-recovery-fixture", 9);
        fixture.pool.transaction(None, async |tx| {
            repository::insert(tx, &hosted).await?;
            tx.execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, $2, 'fixture')",
                &[&fence.token(), &fence.epoch()],
            ).await?;
            anyhow::Ok(())
        }).await?;
        let dir = gobby_test_support::signed_bash::launch_dir()?;
        let binary = dir.path().join("gterm");
        gobby_test_support::signed_bash::link_signed_bash(&binary)?;
        let process = Command::new(&binary)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let pid = process.id().context("fixture host pid")?;
        tokio::fs::write(dir.path().join("gterm.pid"), pid.to_string()).await?;
        tokio::fs::write(dir.path().join("gterm-control.token"), "fixture-token\n").await?;
        let listener = UnixListener::bind(dir.path().join("gterm-control.sock"))?;
        let server = tokio::spawn(async move {
            let mut peers = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                peers.spawn(serve_recovery_peer(stream, pid));
            }
        });
        let options = HostOptions {
            socket_dir: dir.path().to_owned(),
            binary_path: binary,
            machine_id: MACHINE.to_string(),
            health_interval: Duration::from_secs(60),
            ..HostOptions::default()
        };
        let supervisor = Arc::new(HostSupervisor::new(
            options.clone(),
            Arc::new(PostgresEpochAuthority::new(Fixture::connect(&fixture.db)?)),
        ));
        let result = supervisor.start().await;
        if result.is_err() {
            server.abort();
        }
        let info = result?;
        fixture.pool.rebind_fence(fence.clone());
        Ok(Self {
            supervisor,
            options,
            info,
            fence,
            server,
            _process: process,
            _dir: dir,
        })
    }

    async fn claims(&self, pool: &Pool) -> Result<ReconciledSpawnClaims> {
        ReconciledSpawnClaims::recover(pool, &self.fence, &self.supervisor, &self.info).await
    }
}

impl Drop for RecoveryHost {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn serve_recovery_peer(stream: UnixStream, pid: u32) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let request: Value = serde_json::from_str(&line)?;
        let mut reply = match request["method"].as_str() {
            Some("hello") if request["control_token"] == "fixture-token" => json!({
                "ok": true, "protocol_version": PROTOCOL_VERSION, "host_epoch": HOST_EPOCH,
                "version": "fixture", "capabilities": [],
            }),
            Some("ping") => json!({
                "ok": true, "host_epoch": HOST_EPOCH, "version": "fixture", "host_pid": pid, "generation": 1,
            }),
            Some("list") => json!({
                "ok": true, "epoch": HOST_EPOCH, "seq": 0, "terminals": [{
                    "terminal_id": HOSTED, "spawn_key": HOSTED, "host_terminal_id": "prepared",
                    "commit_state": "prepared", "pgid": 401, "start_time": 10,
                }],
            }),
            _ => anyhow::bail!("unexpected recovery fixture method"),
        };
        reply["id"] = request["id"].clone();
        writer.write_all(format!("{reply}\n").as_bytes()).await?;
    }
    Ok(())
}
