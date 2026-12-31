//! Typed monitor checkpoint refs in the held authoritative namespace.

use std::num::NonZeroU64;
use std::path::Path;

use uuid::Uuid;

use super::{CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects, Unavailable};

#[derive(Debug, PartialEq, Eq)]
pub struct CheckpointRef(String);

impl CheckpointRef {
    pub fn new(task: Uuid, sequence: NonZeroU64) -> Self {
        Self(format!("refs/gobby/ckpt/{task}/{sequence}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointRefError {
    #[error("checkpoint ref publication is unavailable")]
    Unavailable,
    #[error("checkpoint ref already exists")]
    Conflict,
    #[error("checkpoint ref publication could not be confirmed")]
    CommitUncertain,
}

impl CheckpointView {
    pub fn highest_checkpoint_sequence(
        &self,
        _held: &HeldCheckoutGit,
        _task: Uuid,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<u64, Unavailable> {
        Err(Unavailable)
    }

    pub fn create_checkpoint_ref(
        &self,
        _held: &HeldCheckoutGit,
        _imported: &ImportedCheckpointObjects,
        _reference: &CheckpointRef,
        _protected: &dyn Fn(&Path) -> bool,
    ) -> Result<(), CheckpointRefError> {
        Err(CheckpointRefError::Unavailable)
    }
}
