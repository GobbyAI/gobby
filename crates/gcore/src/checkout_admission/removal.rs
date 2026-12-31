//! Repository witness for a destructive effect, independent of the database lease.

use std::ffi::OsString;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::Kind;
use crate::git_checkout::{CheckoutIdentity, RemovalConfig, Unavailable};
use crate::git_child::{GitExit, GitOutput, run_git_for_local_removal_with_input};

const REF_TIMEOUT: Duration = Duration::from_secs(10);

mod receipt;
mod stale;
pub use receipt::{Receipt, ReceiptError, ReceiptIntent, Reservation};
pub use stale::{
    BranchDeletion, PreparedMissingWorktree, StaleRemovalIntent, StaleWorktreeError,
    prepare_missing_worktree,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Repository {
    ids: [(u64, u64); 4],
    config: RemovalConfig,
}

impl Repository {
    fn observe(path: &Path) -> Result<Self, Unavailable> {
        let checkout = CheckoutIdentity::at_path(path)?;
        Ok(Self {
            ids: checkout.directory_ids(),
            config: checkout.removal_config()?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct DirectRef {
    name: String,
    oid: String,
}

impl DirectRef {
    fn observe(root: &Path, branch: &str) -> Result<Self, Unavailable> {
        let name = local_ref(branch)?;
        let oid = direct_oid(root, &name)?.ok_or(Unavailable)?;
        Ok(Self { name, oid })
    }

    fn matches(&self, root: &Path) -> Result<bool, Unavailable> {
        Ok(direct_oid(root, &self.name)?.as_deref() == Some(&self.oid))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Witness {
    parent: (u64, u64),
    checkout: Option<Repository>,
    source: Repository,
    branch: Option<DirectRef>,
    base: Option<DirectRef>,
}

impl Witness {
    /// Validate the source configuration and direct local base before creating a checkout.
    pub fn creation_base(source: &Path, base: &str) -> Result<String, Unavailable> {
        Repository::observe(source)?;
        Ok(DirectRef::observe(source, base)?.oid)
    }

    pub fn observe(
        kind: Kind,
        path: &Path,
        source: &Path,
        branch: Option<&str>,
        base: Option<&str>,
    ) -> Result<Self, Unavailable> {
        let checkout = Repository::observe(path)?;
        let source_repo = Repository::observe(source)?;
        let branch_root = match kind {
            Kind::Worktree if checkout.ids[3] == source_repo.ids[3] => source,
            Kind::Worktree => return Err(Unavailable),
            Kind::Clone => path,
        };
        Ok(Self {
            parent: parent_identity(path)?,
            checkout: Some(checkout),
            source: source_repo,
            branch: branch
                .map(|name| DirectRef::observe(branch_root, name))
                .transpose()?,
            base: base
                .map(|name| DirectRef::observe(source, name))
                .transpose()?,
        })
    }

    pub fn observe_absent_clone(path: &Path, source: &Path) -> Result<Self, Unavailable> {
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                parent: parent_identity(path)?,
                checkout: None,
                source: Repository::observe(source)?,
                branch: None,
                base: None,
            }),
            _ => Err(Unavailable),
        }
    }

    /// Capture a branch-only deletion after proving the tree and registration are absent.
    pub fn observe_absent_worktree(
        path: &Path,
        source: &Path,
        branch: &str,
        target: &str,
    ) -> Result<Self, Unavailable> {
        let parent = parent_identity(path)?;
        let source_repo = Repository::observe(source)?;
        let branch = DirectRef::observe(source, branch)?;
        let base = DirectRef::observe(source, target)?;
        verify_tree_absent(path, source, &branch.name)?;
        let witness = Self {
            parent,
            checkout: None,
            source: source_repo,
            branch: Some(branch),
            base: Some(base),
        };
        witness.verify_recorded_merge(source, target)?;
        Ok(witness)
    }

    pub fn check_present(&self, kind: Kind, path: &Path, source: &Path) -> Result<(), Unavailable> {
        self.check_source(path, source)?;
        let branch_root = match kind {
            Kind::Worktree => source,
            Kind::Clone => path,
        };
        if self.checkout.as_ref() != Some(&Repository::observe(path)?)
            || self
                .branch
                .as_ref()
                .is_some_and(|branch| !branch.matches(branch_root).unwrap_or(false))
        {
            return Err(Unavailable);
        }
        Ok(())
    }

    pub fn names_checkout(&self, path: &Path) -> bool {
        self.names_observed_checkout(path, || CheckoutIdentity::at_path(path))
    }

    /// Match the checkout identities against an already-held root directory.
    pub fn names_held_checkout(&self, path: &Path, root: &File) -> bool {
        self.names_observed_checkout(path, || CheckoutIdentity::observe(path, root))
    }

    fn names_observed_checkout(
        &self,
        path: &Path,
        observe: impl FnOnce() -> Result<CheckoutIdentity, Unavailable>,
    ) -> bool {
        parent_identity(path).is_ok_and(|parent| parent == self.parent)
            && self.checkout.as_ref().is_some_and(|checkout| {
                observe().is_ok_and(|identity| identity.directory_ids() == checkout.ids)
            })
    }

    pub fn check_source(&self, path: &Path, source: &Path) -> Result<(), Unavailable> {
        if parent_identity(path)? != self.parent
            || Repository::observe(source)? != self.source
            || self
                .base
                .as_ref()
                .is_some_and(|base| !base.matches(source).unwrap_or(false))
        {
            return Err(Unavailable);
        }
        Ok(())
    }

    /// Verify the removed tree and its registration are absent while its branch is intact.
    pub fn check_retained_branch(&self, path: &Path, source: &Path) -> Result<(), Unavailable> {
        self.check_source(path, source)?;
        let branch = self.branch.as_ref().ok_or(Unavailable)?;
        verify_tree_absent(path, source, &branch.name)?;
        if !branch.matches(source)? {
            return Err(Unavailable);
        }
        Ok(())
    }

    /// Verify ancestry at the exact OIDs used by the branch deletion transaction.
    pub fn verify_recorded_merge(&self, source: &Path, target: &str) -> Result<(), Unavailable> {
        if self.recorded_merge(source, target)? {
            Ok(())
        } else {
            Err(Unavailable)
        }
    }

    fn recorded_merge(&self, source: &Path, target: &str) -> Result<bool, Unavailable> {
        let branch = self.branch.as_ref().ok_or(Unavailable)?;
        let base = self.base.as_ref().ok_or(Unavailable)?;
        if base.name != local_ref(target)? || base.name == branch.name {
            return Err(Unavailable);
        }
        let proof = git(
            source,
            &["merge-base", "--is-ancestor", &branch.oid, &base.oid],
            None,
        )?;
        match proof.status {
            GitExit::Code(0) => Ok(true),
            GitExit::Code(1) => Ok(false),
            _ => Err(Unavailable),
        }
    }

    /// The normal post-tree effect and the matching stage of recovery use the same
    /// atomic comparison. A surviving branch checked out elsewhere is not ours to remove.
    pub fn delete_branch(
        &self,
        path: &Path,
        source: &Path,
        before_write: impl FnOnce() -> bool,
    ) -> Result<(), Unavailable> {
        self.check_source(path, source)?;
        let branch = self.branch.as_ref().ok_or(Unavailable)?;
        verify_tree_absent(path, source, &branch.name)?;
        if direct_oid(source, &branch.name)?.is_none() {
            return Ok(());
        }
        let mut input = String::from("start\n");
        if let Some(base) = &self.base {
            if base.name == branch.name {
                return Err(Unavailable);
            }
            input.push_str(&format!("verify {} {}\n", base.name, base.oid));
        }
        input.push_str(&format!(
            "delete {} {}\nprepare\ncommit\n",
            branch.name, branch.oid
        ));
        if !before_write() {
            return Err(Unavailable);
        }
        if parent_identity(path)? != self.parent || Repository::observe(source)? != self.source {
            return Err(Unavailable);
        }
        verify_tree_absent(path, source, &branch.name)?;
        let result = git(
            source,
            &["update-ref", "--no-deref", "--stdin"],
            Some(input.as_bytes()),
        )?;
        if result.status != GitExit::Code(0) {
            return Err(Unavailable);
        }
        Ok(())
    }
}

pub fn parent_identity(path: &Path) -> Result<(u64, u64), Unavailable> {
    let parent = path.parent().ok_or(Unavailable)?;
    let held = crate::held_directory::open(parent).map_err(|_| Unavailable)?;
    let metadata = held.metadata().map_err(|_| Unavailable)?;
    if !crate::held_directory::still_names(parent, &held) {
        return Err(Unavailable);
    }
    Ok((metadata.dev(), metadata.ino()))
}

/// Only a legacy worktree with no tree, Git registration or branch may be finalized without a
/// native receipt. Never attempt an effect from this check.
pub fn legacy_worktree_removed(
    path: &Path,
    source: &Path,
    branch: &str,
) -> Result<bool, Unavailable> {
    parent_identity(path)?;
    Repository::observe(source)?;
    let branch = local_ref(branch)?;
    verify_tree_absent(path, source, &branch)?;
    Ok(direct_oid(source, &branch)?.is_none())
}

fn verify_tree_absent(path: &Path, source: &Path, branch: &str) -> Result<(), Unavailable> {
    if !matches!(path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound) {
        return Err(Unavailable);
    }
    let result = git(source, &["worktree", "list", "--porcelain", "-z"], None)?;
    if result.status != GitExit::Code(0) {
        return Err(Unavailable);
    }
    let list = std::str::from_utf8(&result.stdout).map_err(|_| Unavailable)?;
    if !stale::proves_absence(list, path, branch).map_err(|_| Unavailable)? {
        return Err(Unavailable);
    }
    Ok(())
}

fn local_ref(branch: &str) -> Result<String, Unavailable> {
    if branch.starts_with("origin/")
        || (branch.starts_with("refs/") && !branch.starts_with("refs/heads/"))
    {
        return Err(Unavailable);
    }
    Ok(if branch.starts_with("refs/heads/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    })
}

fn direct_oid(source: &Path, name: &str) -> Result<Option<String>, Unavailable> {
    if git(source, &["check-ref-format", name], None)?.status != GitExit::Code(0)
        || git(source, &["symbolic-ref", "--quiet", name], None)?.status != GitExit::Code(1)
    {
        return Err(Unavailable);
    }
    let result = git(source, &["rev-parse", "--verify", "--quiet", name], None)?;
    match result.status {
        GitExit::Code(1) => Ok(None),
        GitExit::Code(0) => {
            let oid = std::str::from_utf8(&result.stdout)
                .map_err(|_| Unavailable)?
                .trim();
            if matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Ok(Some(oid.to_owned()))
            } else {
                Err(Unavailable)
            }
        }
        _ => Err(Unavailable),
    }
}

fn git(root: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<GitOutput, Unavailable> {
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    run_git_for_local_removal_with_input(root, &args, stdin, REF_TIMEOUT).map_err(|_| Unavailable)
}
