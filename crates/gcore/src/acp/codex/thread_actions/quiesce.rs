//! Thread-scoped provider operations used by the checked quiesce path.

use super::{CodexClient, CodexThreadActionError};

impl CodexClient {
    /// Lists one page of stored spawned descendants of an exact root thread.
    pub async fn list_spawned_descendants(
        &self,
        _root_thread_id: &str,
        _cursor: Option<&str>,
        _limit: u32,
    ) -> Result<(Vec<String>, Option<String>), CodexThreadActionError> {
        Err(CodexThreadActionError::InvalidReply)
    }

    /// Reads the parent of an exact stored thread without resuming it.
    pub async fn read_spawn_parent(
        &self,
        _thread_id: &str,
    ) -> Result<Option<String>, CodexThreadActionError> {
        Err(CodexThreadActionError::InvalidReply)
    }

    /// Cleans background terminals of the exact named thread.
    pub async fn clean_background_terminals(
        &self,
        _thread_id: &str,
    ) -> Result<(), CodexThreadActionError> {
        Err(CodexThreadActionError::InvalidReply)
    }
}
