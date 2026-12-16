//! Hub reads of the communications tables. Python owns every write while it exists (D19).

use gobby_core::postgres_pool::{Pool, PoolError};
use uuid::Uuid;

use crate::model::{CommsMessage, Direction};

/// The filters and page of a message list, as Python's `list_messages` takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageQuery {
    pub channel_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub direction: Option<Direction>,
    pub limit: i64,
    pub offset: i64,
}

impl Default for MessageQuery {
    /// Python's defaults: no filter, 50 rows from the first.
    fn default() -> Self {
        Self {
            channel_id: None,
            session_id: None,
            direction: None,
            limit: 50,
            offset: 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The read has no native implementation yet; the route keeps Python's answer.
    #[error("communications message reads are not bound")]
    Unbound,
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error("could not read communications messages")]
    Read(#[from] tokio_postgres::Error),
}

/// The messages `query` selects, newest first (`storage/communications.py:551`).
pub async fn list_messages(
    pool: &Pool,
    query: &MessageQuery,
) -> Result<Vec<CommsMessage>, StoreError> {
    let _ = (pool, query);
    Err(StoreError::Unbound)
}
