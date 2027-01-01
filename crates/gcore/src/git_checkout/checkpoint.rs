//! Typed local Git operations for a checkpoint's private view.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::{
    Checkout, CheckoutIdentity, HeldCheckoutGit, REF_TIMEOUT, STATUS_TIMEOUT, Unavailable, success,
};

mod object_import;
mod refs;
mod terminal_branch;
mod terminal_index;
mod terminal_recovery;

pub use refs::{CheckpointRef, CheckpointRefError};
pub use terminal_branch::{TerminalBranchError, TerminalBranchUpdate};
pub use terminal_index::{TerminalIndexError, TerminalIndexOriginal, TerminalIndexReceipt};
pub use terminal_recovery::{TerminalRecoveryPlan, TerminalRecoveryPreparation};

const STATUS_CAP: u64 = 16 * 1024 * 1024;
const OBJECT_ID_CAP: u64 = 4 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct CheckpointTree(String);

impl CheckpointTree {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointCommit(String);

impl CheckpointCommit {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub struct ImportedCheckpointObjects {
    checkpoint: CheckpointCommit,
    inserted: usize,
    verified_existing: usize,
    checkout: CheckoutIdentity,
    object_directory: fs::File,
    objects: Vec<object_import::ObjectWitness>,
}

impl ImportedCheckpointObjects {
    pub fn checkpoint(&self) -> &CheckpointCommit {
        &self.checkpoint
    }

    pub fn inserted(&self) -> usize {
        self.inserted
    }

    pub fn verified_existing(&self) -> usize {
        self.verified_existing
    }

    /// Recheck custody before using this receipt for a later, authorized ref operation.
    pub fn still_names_store(&self, held: &HeldCheckoutGit) -> bool {
        held.identity() == &self.checkout
            && held.open_object_directory().is_ok_and(|current| {
                object_import::same_directory(&current, &self.object_directory)
            })
    }

    #[cfg(test)]
    pub(super) fn resample_fixture_witnesses(&mut self) -> std::io::Result<()> {
        object_import::resample_fixture_witnesses(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectImportFailure {
    Unavailable,
    Collision,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("checkpoint object import stopped after {inserted} insertions ({failure:?})")]
pub struct ObjectImportError {
    pub inserted: usize,
    pub failure: ObjectImportFailure,
}

/// A held checkout with an owned index, object store and ref snapshot.
pub struct CheckpointView {
    checkout: Checkout,
}

impl CheckpointView {
    pub async fn open(held: &HeldCheckoutGit) -> Result<Self, Unavailable> {
        let checkout = Checkout::open_verified(held.identity()).await?;
        // Keep the held status restriction for checkouts with gitlinks.
        if checkout.holds_gitlink {
            return Err(Unavailable);
        }
        let config = checkout.snapshot.path().join("checkpoint-config");
        held.write_checkpoint_config(&config)
            .await
            .map_err(|_| Unavailable)?;
        tokio::task::spawn_blocking(move || {
            let directory = checkout.snapshot.path();
            fs::rename(config, directory.join("config")).map_err(|_| Unavailable)?;
            isolate_objects(directory)?;
            checkout.confirm()?;
            Ok(Self { checkout })
        })
        .await
        .map_err(|_| Unavailable)?
    }

    /// Monitor status, including the checkout's configured untracked-file policy.
    pub async fn status(&self) -> Result<Vec<u8>, Unavailable> {
        self.run(
            &["status", "--porcelain=v1", "-z"],
            STATUS_TIMEOUT,
            STATUS_CAP,
        )
        .await
    }

    /// Terminal checkpoint status with all untracked leaves and both rename paths.
    pub async fn status_all(&self) -> Result<Vec<u8>, Unavailable> {
        self.run(
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            STATUS_TIMEOUT,
            STATUS_CAP,
        )
        .await
    }

    pub async fn head(&self) -> Result<CheckpointCommit, Unavailable> {
        self.object_id(&["rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .map(CheckpointCommit)
    }

    pub async fn write_tree(&mut self) -> Result<CheckpointTree, Unavailable> {
        self.object_id(&["write-tree"]).await.map(CheckpointTree)
    }

    pub async fn stage_tracked(&mut self) -> Result<(), Unavailable> {
        self.run(&["add", "-u"], STATUS_TIMEOUT, STATUS_CAP).await?;
        Ok(())
    }

    /// Reset the private index to the pinned parent and stage the caller's admitted paths.
    /// The caller must check the full terminal dirty set before and after staging.
    pub async fn stage_admitted(
        &mut self,
        parent: &CheckpointCommit,
        paths: &BTreeSet<String>,
    ) -> Result<(), Unavailable> {
        if paths.is_empty() || self.head().await? != *parent {
            return Err(Unavailable);
        }
        let mut pathspecs = Vec::new();
        for path in paths {
            if path.as_bytes().contains(&0)
                || path.split('/').any(|part| matches!(part, "" | "." | ".."))
                || (pathspecs.len() as u64)
                    .saturating_add(path.len() as u64)
                    .saturating_add(1)
                    > STATUS_CAP
            {
                return Err(Unavailable);
            }
            pathspecs.extend_from_slice(path.as_bytes());
            pathspecs.push(0);
        }
        let directory = self.checkout.snapshot.path().to_owned();
        let pathspec_file = tokio::task::spawn_blocking(move || {
            let mut file = tempfile::NamedTempFile::new_in(directory)?;
            file.write_all(&pathspecs)?;
            Ok::<_, std::io::Error>(file)
        })
        .await
        .map_err(|_| Unavailable)?
        .map_err(|_| Unavailable)?;
        let pathspec_arg = format!(
            "--pathspec-from-file={}",
            pathspec_file.path().to_str().ok_or(Unavailable)?
        );
        self.run(&["read-tree", parent.as_str()], STATUS_TIMEOUT, STATUS_CAP)
            .await?;
        self.run(
            &["add", "-A", &pathspec_arg, "--pathspec-file-nul"],
            STATUS_TIMEOUT,
            STATUS_CAP,
        )
        .await?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn private_git_dir(&self) -> &Path {
        self.checkout.snapshot.path()
    }

    pub async fn commit_tree(
        &mut self,
        tree: &CheckpointTree,
        parent: &CheckpointCommit,
        message: &str,
    ) -> Result<CheckpointCommit, Unavailable> {
        self.commit_with_options(tree, parent, message, &[]).await
    }

    /// Write a terminal recovery commit with the coordinator's fixed identity.
    pub async fn commit_terminal_tree(
        &mut self,
        tree: &CheckpointTree,
        parent: &CheckpointCommit,
        message: &str,
    ) -> Result<CheckpointCommit, Unavailable> {
        self.commit_with_options(
            tree,
            parent,
            message,
            &[
                "-c",
                "author.name=Gobby Coordinator",
                "-c",
                "author.email=gobby-coordinator@localhost",
                "-c",
                "committer.name=Gobby Coordinator",
                "-c",
                "committer.email=gobby-coordinator@localhost",
            ],
        )
        .await
    }

    /// Import locally generated loose objects while the caller retains its checkout write hold.
    /// This blocking operation must complete under that hold. It changes no refs or index.
    pub fn import_loose_objects(
        &mut self,
        held: &HeldCheckoutGit,
        checkpoint: &CheckpointCommit,
    ) -> Result<ImportedCheckpointObjects, ObjectImportError> {
        object_import::import(&self.checkout, held, checkpoint)
    }

    async fn commit_with_options(
        &self,
        tree: &CheckpointTree,
        parent: &CheckpointCommit,
        message: &str,
        options: &[&str],
    ) -> Result<CheckpointCommit, Unavailable> {
        let mut args = options.to_vec();
        args.extend_from_slice(&[
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            tree.as_str(),
            "-p",
            parent.as_str(),
            "-m",
            message,
        ]);
        self.object_id(&args).await.map(CheckpointCommit)
    }

    async fn object_id(&self, args: &[&str]) -> Result<String, Unavailable> {
        let output = self.run(args, REF_TIMEOUT, OBJECT_ID_CAP).await?;
        let oid = std::str::from_utf8(&output)
            .map_err(|_| Unavailable)?
            .strip_suffix('\n')
            .ok_or(Unavailable)?;
        if !self.checkout.is_full_oid(oid) {
            return Err(Unavailable);
        }
        Ok(oid.to_owned())
    }

    async fn run(
        &self,
        args: &[&str],
        timeout: std::time::Duration,
        cap: u64,
    ) -> Result<Vec<u8>, Unavailable> {
        let mut command_args = vec!["-c", "gc.auto=0", "-c", "maintenance.auto=false"];
        command_args.extend_from_slice(args);
        success(
            self.checkout
                .run_capped(&command_args, timeout, cap)
                .await?,
        )
    }
}

fn isolate_objects(directory: &Path) -> Result<(), Unavailable> {
    let primary = directory.join("objects");
    let alternate = directory.join("read-objects");
    let alternate_bytes = alternate.as_os_str().as_bytes();
    if !alternate.is_absolute() || alternate_bytes.contains(&b'\n') {
        return Err(Unavailable);
    }
    // The former object directory has only read links and never contains its own alternates.
    fs::rename(&primary, &alternate).map_err(|_| Unavailable)?;
    fs::create_dir(&primary).map_err(|_| Unavailable)?;
    let info = primary.join("info");
    fs::create_dir(&info).map_err(|_| Unavailable)?;
    let mut line = alternate_bytes.to_vec();
    line.push(b'\n');
    fs::write(info.join("alternates"), line).map_err(|_| Unavailable)
}
