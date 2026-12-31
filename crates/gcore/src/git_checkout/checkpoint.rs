//! Typed local Git operations for a checkpoint's private view.

use super::{HeldCheckoutGit, Unavailable};

#[derive(Debug, PartialEq, Eq)]
pub struct CheckpointTree(String);

impl CheckpointTree {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckpointCommit(String);

impl CheckpointCommit {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct CheckpointView;

impl CheckpointView {
    pub async fn open(_held: &HeldCheckoutGit) -> Result<Self, Unavailable> {
        Err(Unavailable)
    }

    pub async fn status(&self) -> Result<Vec<u8>, Unavailable> {
        Err(Unavailable)
    }

    pub async fn head(&self) -> Result<CheckpointCommit, Unavailable> {
        Err(Unavailable)
    }

    pub async fn write_tree(&mut self) -> Result<CheckpointTree, Unavailable> {
        Err(Unavailable)
    }

    pub async fn stage_tracked(&mut self) -> Result<(), Unavailable> {
        Err(Unavailable)
    }

    pub async fn commit_tree(
        &mut self,
        _tree: &CheckpointTree,
        _parent: &CheckpointCommit,
        _message: &str,
    ) -> Result<CheckpointCommit, Unavailable> {
        Err(Unavailable)
    }
}
