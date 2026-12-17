use gobby_core::postgres_pool::TransactionError;
use uuid::Uuid;

use crate::clear_pane_label;

use super::{FIRST, SECOND, fixture::Fixture};

const FIRST_TERMINAL: &str = "a3110000-0000-4000-8000-000000000016";
const SECOND_TERMINAL: &str = "a3110000-0000-4000-8000-000000000017";

async fn label_first_pane(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .seed(&format!(
            "UPDATE workspace_panes SET label = 'Prior session', updated_at = '2000-01-01 UTC'
             WHERE id = '{FIRST}';"
        ))
        .await
}

#[tokio::test]
async fn commit_clears_label_and_returns_pane_id() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    label_first_pane(&fixture).await?;
    let terminal = FIRST_TERMINAL.parse()?;
    let pane: Uuid = FIRST.parse()?;

    let cleared = fixture
        .pool
        .transaction(None, async |tx| clear_pane_label(tx, terminal).await)
        .await?;
    assert_eq!(cleared, Some(pane));

    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT label, updated_at > '2000-01-01 UTC' FROM workspace_panes WHERE id = $1",
            &[&pane],
        )
        .await?;
    assert_eq!(row.try_get::<_, Option<String>>(0)?, None);
    assert!(row.try_get::<_, bool>(1)?);
    Ok(())
}

#[tokio::test]
async fn rollback_preserves_original_label_and_timestamp() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    label_first_pane(&fixture).await?;
    let before = fixture.snapshot().await?;
    let terminal = FIRST_TERMINAL.parse()?;
    let pane: Uuid = FIRST.parse()?;

    let result: anyhow::Result<()> = fixture
        .pool
        .transaction(None, async |tx| {
            assert_eq!(clear_pane_label(tx, terminal).await?, Some(pane));
            let row = tx
                .query_one("SELECT label FROM workspace_panes WHERE id = $1", &[&pane])
                .await?;
            assert_eq!(row.try_get::<_, Option<String>>(0)?, None);
            anyhow::bail!("rollback requested by caller");
        })
        .await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "rollback requested by caller"
    );
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn already_null_and_unbound_terminals_leave_panes_untouched() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(&format!(
            "UPDATE workspace_panes SET label = 'Unbound pane', terminal_id = NULL
             WHERE id = '{SECOND}';"
        ))
        .await?;
    let before = fixture.snapshot().await?;
    let terminals = [FIRST_TERMINAL.parse()?, SECOND_TERMINAL.parse()?];

    fixture
        .pool
        .transaction(None, async |tx| {
            for terminal in terminals {
                assert_eq!(clear_pane_label(tx, terminal).await?, None);
            }
            Ok::<_, TransactionError>(())
        })
        .await?;
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}
