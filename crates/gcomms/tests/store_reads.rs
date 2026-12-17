//! The communications store reads the rows Python's `LocalCommunicationsStore` writes
//! (`src/gobby/storage/communications.py`), over an isolated run database. The rows are the
//! recorded captures (`tests/contracts/v3/comms_ext_messages_row_*.json`), planted verbatim.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_comms::store::{self, MessageQuery};
use hub::Fixture;
use serde_json::Value;

/// Every column of each captured Python-written row reads back verbatim: jsonb metadata
/// (flat, nested platform payload), null and set platform ids, identity and session, the
/// failed row's error, and microsecond `created_at`, newest first.
#[tokio::test]
async fn python_written_messages_read_back_verbatim() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let planted = db.plant_captures().await?;

    let read = store::list_messages(&db.pool, &MessageQuery::default()).await;
    assert!(
        read.is_ok(),
        "the store reads the Python-written rows: {read:?}"
    );
    let read = read?
        .iter()
        .map(|message| without_instant(serde_json::to_value(message)?))
        .collect::<Result<Vec<_>>>()?;
    let newest_first = planted
        .into_iter()
        .rev()
        .map(without_instant)
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(read, newest_first);
    Ok(())
}

/// A row's `created_at` as an instant, and its other columns: the instant is compared by
/// value, since the recording normalizes it and its text spelling is the route's concern.
fn without_instant(row: Value) -> Result<(DateTime<Utc>, Value)> {
    let mut row = row;
    let fields = row.as_object_mut().context("a message row")?;
    let created_at = fields
        .remove("created_at")
        .and_then(|text| text.as_str().map(str::to_owned))
        .context("a created_at")?;
    let instant = DateTime::parse_from_rfc3339(&created_at)?.with_timezone(&Utc);
    Ok((instant, row))
}
