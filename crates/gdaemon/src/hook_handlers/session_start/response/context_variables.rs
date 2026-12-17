use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;
use time::OffsetDateTime;

use super::super::admission::StartRow;
use super::StartEffect;

pub trait UserProfileReader: Sync {
    fn read(&self) -> StartEffect<'_, String>;
}

pub async fn seed_user_profile(
    _pool: &Pool,
    _row: &StartRow,
    _reader: &impl UserProfileReader,
) -> Result<(), HandlerError> {
    Ok(())
}

pub async fn reset_agent_context(_pool: &Pool, _row: &StartRow) -> Result<(), HandlerError> {
    Ok(())
}

pub async fn persist_task_context(
    _pool: &Pool,
    _row: &StartRow,
    _text: &str,
) -> Result<(), HandlerError> {
    Ok(())
}

pub async fn stamp_compact_notification(
    _pool: &Pool,
    _row: &StartRow,
    _received_at: OffsetDateTime,
) -> Result<(), HandlerError> {
    Ok(())
}
