//! The claims of unfinished launches across a daemon start, through the daemon's own settler.

use gobby_terminals::control::Inventory;
use gobby_terminals::host::EpochSnapshot;
use gobby_terminals::local_spawn::Launching;
use gobby_terminals::settler::{HostEffects, Settler};

use super::*;
use crate::state_services::tests::launching_settler;

/// Longer than any fixture row is old.
const NEVER: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

struct Daemon {
    fixture: Fixture,
    recovery: RecoveryHost,
    pool: Arc<Pool>,
    occupancy: Arc<SpawnOccupancy>,
    launching: Launching,
}

impl Daemon {
    async fn new() -> Result<Self> {
        let fixture = Fixture::new().await?;
        let recovery = RecoveryHost::new(&fixture).await?;
        let pool = Arc::new(Fixture::connect(&fixture.db)?);
        pool.rebind_fence(recovery.fence.clone());
        Ok(Self {
            fixture,
            recovery,
            pool,
            occupancy: Arc::default(),
            launching: Launching::default(),
        })
    }

    fn settler(&self, spawn_in_doubt: Duration) -> Result<Settler<impl HostEffects>> {
        launching_settler(
            &self.pool,
            self.recovery.fence.clone(),
            spawn_in_doubt,
            Arc::clone(&self.recovery.supervisor),
            self.recovery.options.clone(),
            Arc::clone(&self.occupancy),
            self.launching.clone(),
        )
    }

    async fn state(&self, terminal: Uuid) -> Result<State> {
        let row = self
            .fixture
            .pool
            .transaction(None, async |tx| repository::get(tx, terminal).await)
            .await?;
        Ok(row.context("the terminal row is gone")?.state)
    }
}

async fn recover(settler: &Settler<impl HostEffects>, listed: Vec<Value>) -> Result<()> {
    let epochs = EpochSnapshot {
        machine_id: MACHINE,
        current_epoch: Some(HOST_EPOCH.into()),
        exited_epochs: Default::default(),
    };
    let inventory = Inventory {
        epoch: HOST_EPOCH.into(),
        seq: 0,
        terminals: listed,
    };
    settler.recover(&epochs, &inventory, &[]).await
}

/// The prepared child, as the fixture's host lists it.
fn hosted() -> Value {
    json!({
        "terminal_id": HOSTED, "spawn_key": HOSTED, "host_terminal_id": "prepared",
        "commit_state": "prepared", "pgid": 401, "start_time": 10,
    })
}

#[tokio::test]
async fn recovery_restores_the_claims_of_unfinished_launches() -> Result<()> {
    let daemon = Daemon::new().await?;
    let settler = daemon.settler(NEVER)?;

    recover(&settler, vec![hosted()]).await?;

    assert!(settler.ready().borrow().is_some());
    assert_eq!(daemon.occupancy.holds_all(&restored_claims()), Ok(true));
    assert_eq!(daemon.state(HOSTED).await?, State::Pending);
    Ok(())
}

#[tokio::test]
async fn unknown_claims_withhold_readiness() -> Result<()> {
    let daemon = Daemon::new().await?;
    daemon
        .fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET spawn_key = 'workspace:bad:key' WHERE id = $1",
            &[&ATTEMPT.terminal_id],
        )
        .await?;
    let settler = daemon.settler(NEVER)?;

    let recovered = recover(&settler, vec![hosted()]).await;

    assert!(recovered.is_err(), "the claims cannot be known");
    assert!(settler.ready().borrow().is_none());
    assert_eq!(
        daemon.occupancy.terminal_spawns_in_doubt(&[HOSTED]),
        Err(OccupancyError::Unavailable)
    );
    Ok(())
}

/// The host's stream can break and recover many times in the life of one daemon.
#[tokio::test]
async fn a_later_recovery_keeps_the_claims_and_releases_a_settled_one() -> Result<()> {
    let daemon = Daemon::new().await?;
    let settler = daemon.settler(Duration::from_secs(150))?;
    recover(&settler, vec![hosted()]).await?;
    assert_eq!(
        daemon.occupancy.terminal_spawns_in_doubt(&[HOSTED]),
        Ok(vec![HOSTED])
    );

    recover(&settler, vec![hosted()]).await?;
    assert!(settler.ready().borrow().is_some());
    assert_eq!(
        daemon.occupancy.terminal_spawns_in_doubt(&[HOSTED]),
        Ok(vec![HOSTED]),
        "the host still lists the child, however old its launch is"
    );
    assert_eq!(daemon.state(HOSTED).await?, State::Pending);

    recover(&settler, Vec::new()).await?;
    assert_eq!(daemon.state(HOSTED).await?, State::Exited);
    assert_eq!(
        daemon.occupancy.terminal_spawns_in_doubt(&[HOSTED]),
        Ok(Vec::new())
    );
    Ok(())
}

/// The placement cannot be read while its launch settles, and can be read again later.
#[tokio::test]
async fn a_settled_placement_is_released_once_it_can_be_read_again() -> Result<()> {
    let daemon = Daemon::new().await?;
    let settler = daemon.settler(Duration::from_secs(150))?;
    let hold = daemon.launching.hold(ATTEMPT.terminal_id);
    recover(&settler, vec![hosted()]).await?;
    let in_flight = || {
        daemon
            .occupancy
            .workspace_spawns_in_flight(&[ATTEMPT.pane_id])
    };
    assert_eq!(in_flight(), Ok(vec![ATTEMPT.pane_id]));
    let database = daemon.fixture.pool.get().await?;
    database
        .execute(
            "DELETE FROM workspace_panes WHERE id = $1",
            &[&ATTEMPT.pane_id],
        )
        .await?;
    // Only the login role owns the tables of the run database.
    database
        .batch_execute(
            "RESET ROLE; ALTER TABLE workspaces RENAME TO unreadable_workspaces; \
             SET ROLE gobby_daemon_runtime",
        )
        .await?;

    drop(hold);
    recover(&settler, vec![hosted()]).await?;
    assert_eq!(daemon.state(ATTEMPT.terminal_id).await?, State::Exited);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        in_flight(),
        Ok(vec![ATTEMPT.pane_id]),
        "nothing proves yet that the placement has settled"
    );

    database
        .batch_execute(
            "RESET ROLE; ALTER TABLE unreadable_workspaces RENAME TO workspaces; \
             SET ROLE gobby_daemon_runtime",
        )
        .await?;
    let released = tokio::time::timeout(Duration::from_secs(15), async {
        while in_flight() != Ok(Vec::new()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        released.is_ok(),
        "the claims stay until the daemon restarts"
    );
    assert_eq!(
        daemon
            .occupancy
            .terminal_spawns_in_doubt(&[ATTEMPT.terminal_id]),
        Ok(Vec::new())
    );
    Ok(())
}

/// The fixture's workspace attempt is old and its host does not list it.
#[tokio::test]
async fn a_running_launch_keeps_its_row_until_it_ends() -> Result<()> {
    let daemon = Daemon::new().await?;
    let settler = daemon.settler(Duration::from_secs(150))?;
    let hold = daemon.launching.hold(ATTEMPT.terminal_id);

    recover(&settler, vec![hosted()]).await?;
    assert_eq!(daemon.state(ATTEMPT.terminal_id).await?, State::Pending);

    drop(hold);
    recover(&settler, vec![hosted()]).await?;
    assert_eq!(daemon.state(ATTEMPT.terminal_id).await?, State::Exited);
    Ok(())
}
