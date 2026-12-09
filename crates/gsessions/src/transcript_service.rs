//! Row-backed transcript reader contract.

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::transcripts::{raw_read::TranscriptRoots, render::RenderedMessage};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TranscriptReaderError {
    #[error("transcript reader is not implemented")]
    Unsupported,
    #[error("session belongs to another machine")]
    ForeignMachine,
    #[error("session not found")]
    SessionNotFound,
}

pub async fn get_rendered_messages(
    _pool: &Pool,
    _roots: &TranscriptRoots<'_>,
    _local_machine_id: Uuid,
    _session_id: Uuid,
    _limit: Option<i64>,
    _offset: i64,
) -> Result<Vec<RenderedMessage>, TranscriptReaderError> {
    Err(TranscriptReaderError::Unsupported)
}
