use std::{io, sync::Arc};

use gobby_agents::spawn_occupancy::ReconciledSpawnClaims;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::host::{HostInfo, HostOptions, HostSupervisor, PostgresEpochAuthority};

use super::*;
use crate::startup::workspace_occupancy;

#[tokio::test]
async fn startup_refuses_unavailable_host_inventory() -> Result<()> {
    let fixture = Fixture::new().await?;
    let dir = tempfile::tempdir()?;
    let supervisor = HostSupervisor::new(
        HostOptions {
            socket_dir: dir.path().to_owned(),
            binary_path: dir.path().join("unused-host"),
            machine_id: MACHINE.to_string(),
            ..HostOptions::default()
        },
        Arc::new(PostgresEpochAuthority::new(Fixture::connect(&fixture.db)?)),
    );
    let fence = WriteFence::new("workspace-recovery-fixture", 9);
    let info = HostInfo {
        pid: 401,
        epoch: "unobservable-host".into(),
        version: "fixture".into(),
        adopted: false,
        start_fingerprint: None,
    };
    let owner = SpawnOccupancy::default();
    let held = marked_owner()?;
    for target in [&owner, &held] {
        let proof = ReconciledSpawnClaims::recover(&fixture.pool, &fence, &supervisor, &info).await;
        let error =
            workspace_occupancy::restore(&fixture.pool, MACHINE, &info, &fence, target, proof)
                .await
                .expect_err("unsupported inventory must refuse before changing occupancy");
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::Unsupported),
            "expected an unsupported inventory error, got {error:#}"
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
    Ok(())
}
