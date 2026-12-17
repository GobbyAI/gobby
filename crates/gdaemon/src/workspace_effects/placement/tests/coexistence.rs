use std::sync::Arc;

use gobby_terminals::{SpawnOwners, WorkspaceReadSweeper};

use crate::workspace_effects::owners::CoexistingOwners;

use super::*;

const PYTHON_PANE: Uuid = Uuid::from_u128(31);
const DEAD_PANE: Uuid = Uuid::from_u128(32);
const DEAD_TERMINAL: Uuid = Uuid::from_u128(33);

struct PythonReservation;

impl SpawnOwners for PythonReservation {
    async fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        Ok(ids
            .iter()
            .copied()
            .filter(|id| *id == PYTHON_PANE)
            .collect())
    }

    async fn terminal_spawns_in_doubt(&self, _: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        Ok(Vec::new())
    }
}

async fn add_python_reservation_and_dead_pane(pool: &Pool) -> Result<()> {
    let mut dead = pending();
    dead.id = DEAD_TERMINAL;
    dead.spawn_key = Some("fixture-dead-control".into());
    dead.state = State::Exited;
    let layout = json!({"kind": "split", "axis": "horizontal", "ratio": 0.5, "children": [
        {"kind": "pane", "pane_id": ATTEMPT.pane_id},
        {"kind": "split", "axis": "vertical", "ratio": 0.5, "children": [
            {"kind": "pane", "pane_id": PYTHON_PANE},
            {"kind": "pane", "pane_id": DEAD_PANE}
        ]}
    ]});
    pool.transaction(None, async |tx| {
        repository::insert(tx, &dead).await?;
        tx.execute(
            "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
             VALUES ($1, $2, 2, NULL, true), ($3, $2, 3, $4, false)",
            &[&PYTHON_PANE, &TAB, &DEAD_PANE, &DEAD_TERMINAL],
        )
        .await?;
        tx.execute(
            "UPDATE workspace_tabs SET layout = $1::text::jsonb WHERE id = $2",
            &[&layout.to_string(), &TAB],
        )
        .await?;
        Ok(())
    })
    .await
}

async fn visible_panes(pool: &Pool) -> Result<Vec<Uuid>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id FROM workspace_panes WHERE tab_id = $1 ORDER BY id",
            &[&TAB],
        )
        .await?;
    rows.into_iter().map(|row| Ok(row.try_get(0)?)).collect()
}

#[tokio::test]
async fn shared_sweep_preserves_both_reservations_after_native_owner_restore() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Pending).await?;
    add_python_reservation_and_dead_pane(&fixture.pool).await?;
    let pool = Arc::new(Fixture::connect(&fixture.db)?);
    let native = Arc::new(SpawnOccupancy::default());
    restore(&pool, MACHINE, &native, ready(Ok(Vec::new()))).await?;

    for (ws, mcp) in [(false, false), (true, false), (false, true)] {
        assert!(
            WorkspaceReadSweeper::bind(
                Arc::clone(&pool),
                CoexistingOwners {
                    python: PythonReservation,
                    _native: Arc::clone(&native)
                },
                ws,
                mcp,
            )
            .is_none()
        );
    }
    assert_eq!(
        visible_panes(&pool).await?,
        [ATTEMPT.pane_id, PYTHON_PANE, DEAD_PANE]
    );

    let service = WorkspaceReadSweeper::bind(
        Arc::clone(&pool),
        CoexistingOwners {
            python: PythonReservation,
            _native: native,
        },
        true,
        true,
    )
    .context("joint native selection binds one read sweeper")?;
    service
        .sweep(WORKSPACE, true)
        .await
        .map_err(|error| anyhow::anyhow!(error.reason))?;
    assert_eq!(visible_panes(&pool).await?, [ATTEMPT.pane_id, PYTHON_PANE]);
    assert_eq!(read_attempt(&pool).await?.state, State::Pending);
    Ok(())
}
