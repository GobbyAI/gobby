//! Typed Git facts about a local checkout, read without Git ever loading the checkout's own
//! configuration.
//!
//! [`Checkout::open`] holds the checkout root, verifies its `.git` marker and metadata identity,
//! and copies `HEAD`, the refs and the index through descriptor-relative no-follow opens into a
//! private snapshot directory whose `config` the daemon writes itself. Every Git command runs
//! against that snapshot with a cleared environment, so the checkout's config, includes, hooks,
//! filters and helpers are never consumed. Objects are read from the checkout's verified object
//! directory, and the seam returns counts, booleans and names only, never object content.

use std::path::Path;

/// The read cannot answer: the checkout failed verification, holds metadata the snapshot does
/// not carry, or Git failed or ran out of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unavailable;

/// Commits on each side of `reference...HEAD`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AheadBehind {
    pub ahead: u64,
    pub behind: u64,
}

/// A verified snapshot of one checkout's Git metadata.
#[derive(Debug)]
pub struct Checkout {
    current_branch: String,
}

impl Checkout {
    /// Opens the checkout at `root` and takes its snapshot.
    pub async fn open(root: &Path) -> Result<Self, Unavailable> {
        let _ = root;
        Err(Unavailable)
    }

    /// The branch `HEAD` names, or the empty string when `HEAD` is detached, as
    /// `git branch --show-current` prints it.
    pub fn current_branch(&self) -> &str {
        &self.current_branch
    }

    /// Whether a tracked file differs from the index in the worktree: the second column of
    /// `git status --porcelain`. Unavailable when the index holds a gitlink.
    pub async fn has_uncommitted(&self) -> Result<bool, Unavailable> {
        Err(Unavailable)
    }

    /// `git rev-list --count --left-right reference...HEAD`.
    pub async fn ahead_behind(&self, reference: &str) -> Result<AheadBehind, Unavailable> {
        let _ = reference;
        Err(Unavailable)
    }

    /// `git merge-base --is-ancestor ancestor descendant`.
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, Unavailable> {
        let _ = (ancestor, descendant);
        Err(Unavailable)
    }

    /// `git for-each-ref --format=%(refname:short)`, one name per ref.
    pub async fn short_ref_names(&self) -> Result<Vec<String>, Unavailable> {
        Err(Unavailable)
    }
}

#[cfg(test)]
#[path = "git_checkout/tests.rs"]
mod tests;
