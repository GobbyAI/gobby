//! Typed local Git operations for a checkpoint's private view.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::{Checkout, HeldCheckoutGit, REF_TIMEOUT, STATUS_TIMEOUT, Unavailable, success};

const STATUS_CAP: u64 = 16 * 1024 * 1024;
const OBJECT_ID_CAP: u64 = 4 * 1024;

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
        held.write_effective_config(&config, None)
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

    pub async fn status(&self) -> Result<Vec<u8>, Unavailable> {
        self.run(
            &["status", "--porcelain=v1", "-z"],
            STATUS_TIMEOUT,
            STATUS_CAP,
        )
        .await
    }

    pub async fn status_all(&self) -> Result<Vec<u8>, Unavailable> {
        Err(Unavailable)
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

    pub async fn stage_admitted(
        &mut self,
        _parent: &CheckpointCommit,
        _paths: &BTreeSet<String>,
    ) -> Result<(), Unavailable> {
        Err(Unavailable)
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
        self.object_id(&[
            "-c",
            "user.name=Gobby Coordinator",
            "-c",
            "user.email=gobby-coordinator@localhost",
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            tree.as_str(),
            "-p",
            parent.as_str(),
            "-m",
            message,
        ])
        .await
        .map(CheckpointCommit)
    }

    pub async fn commit_terminal_tree(
        &mut self,
        tree: &CheckpointTree,
        parent: &CheckpointCommit,
        message: &str,
    ) -> Result<CheckpointCommit, Unavailable> {
        self.commit_tree(tree, parent, message).await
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
