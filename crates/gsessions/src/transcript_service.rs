//! Row-backed transcript reader contract.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::transcripts::{raw_read::TranscriptRoots, render::RenderedMessage};

/// The one transcript service the HTTP routes and the MCP tools share: the serve pool and
/// the daemon home, whose `machine_id` file is the verified local identity.
pub struct TranscriptHost {
    _pool: Arc<Pool>,
    _home: PathBuf,
}

impl TranscriptHost {
    pub fn new(pool: Arc<Pool>, home: PathBuf) -> Self {
        Self {
            _pool: pool,
            _home: home,
        }
    }
}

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
