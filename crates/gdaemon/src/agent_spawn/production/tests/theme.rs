//! Whose colours a natively launched child starts on.

use chrono::Utc;
use gobby_terminals::repository::{Backend as TerminalBackend, Ownership, State, Terminal};

use super::*;

const EPOCH: &str = "epoch-E";

#[tokio::test]
async fn a_child_takes_the_colours_of_its_spawners_own_pane() -> Result<()> {
    let database = tokio::task::spawn_blocking(test_database).await??;
    let result = exercise_spawner_pane(database.url()).await;
    tokio::task::spawn_blocking(move || database.teardown()).await??;
    result
}

async fn exercise_spawner_pane(url: &str) -> Result<()> {
    let pool = test_pool(url)?;
    let [machine, project, user, run, spawner] = [(); 5].map(|()| Uuid::new_v4());
    seed_pending_run(&*pool.get().await?, machine, project, user, run, spawner).await?;
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    assert_eq!(spawner_pane(&pool, Uuid::new_v4()).await?, None, "unknown");
    assert_eq!(spawner_pane(&pool, spawner).await?, None, "no pane");

    // A session started in an open pane is named there only by its terminal context.
    let named = insert(&pool, machine, project, None).await?;
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET session_type = 'terminal',
                    terminal_context = jsonb_build_object('gobby_terminal_id', $2::text)
             WHERE id = $1",
            &[&spawner, &named.to_string()],
        )
        .await?;
    assert_eq!(
        spawner_pane(&pool, spawner).await?,
        None,
        "a pane that is not on a host yet has no colours"
    );
    go_live(&pool, named, "slot-named").await?;
    assert_eq!(
        spawner_pane(&pool, spawner).await?,
        Some(pane("slot-named"))
    );

    let bound = insert(&pool, machine, project, Some(spawner)).await?;
    go_live(&pool, bound, "slot-bound").await?;
    assert_eq!(
        spawner_pane(&pool, spawner).await?,
        Some(pane("slot-bound")),
        "the bound pane comes first"
    );
    Ok(())
}

fn pane(slot: &str) -> ThemeSource {
    ThemeSource {
        host_epoch: EPOCH.into(),
        host_terminal_id: slot.into(),
    }
}

async fn insert(
    pool: &Pool,
    machine_id: Uuid,
    project_id: Uuid,
    session_id: Option<Uuid>,
) -> Result<Uuid> {
    let (id, now) = (Uuid::new_v4(), Utc::now());
    let row = Terminal {
        id,
        backend: TerminalBackend::Native,
        ownership: Ownership::Gobby,
        state: State::Pending,
        spawn_key: Some(id.to_string()),
        machine_id,
        project_id,
        session_id,
        agent_run_id: None,
        locator: None,
        locator_key: None,
        title: None,
        host_epoch: None,
        rows: None,
        cols: None,
        attempt_generation: 1,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    };
    pool.transaction(None, async |tx| {
        repository::insert(tx, &row).await?;
        anyhow::Ok(())
    })
    .await?;
    Ok(id)
}

async fn go_live(pool: &Pool, terminal: Uuid, slot: &str) -> Result<()> {
    let key = format!("native:{EPOCH}:{slot}");
    let live = pool
        .transaction(None, async |tx| {
            anyhow::Ok(repository::promote_live_in(tx, terminal, slot, &key, EPOCH).await?)
        })
        .await?;
    ensure!(live, "the fixture pane did not go live");
    Ok(())
}
