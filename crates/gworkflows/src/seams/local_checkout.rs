//! The hub's own disk, read for a hub-local delivery.

mod prefix;
mod probes;

use super::checkout::LocalProof;
use gobby_core::git_child::{self, GitChildError, GitOutput};
use prefix::{PREFIX_READ_TIMEOUT, PrefixReads, read_prefix_now};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) use prefix::PrefixRead;

/// Reads of the hub's checkout. One value serves the process, so prefix reads parked
/// by an earlier delivery still count against later ones.
#[derive(Default)]
pub struct LocalCheckout {
    prefix_reads: PrefixReads,
    #[cfg(test)]
    proofs: Option<TestProofs>,
}

/// Stand-ins for the checked patch read and the UV proof until their pairs land.
#[cfg(test)]
pub(super) struct TestProofs {
    pub(super) _patch: fn(&Path, &Path) -> LocalProof<Vec<u8>>,
    pub(super) _uv: fn(&Path) -> LocalProof<()>,
}

#[cfg(test)]
impl LocalCheckout {
    pub(super) fn with_test_proofs(proofs: TestProofs) -> Self {
        Self {
            proofs: Some(proofs),
            ..Self::default()
        }
    }
}

impl LocalCheckout {
    /// `any(Path(cwd, path).exists() for path in paths)` (`_normalization_git.py:234`).
    pub(super) fn path_exists(&self, cwd: &Path, paths: &[PathBuf]) -> bool {
        paths.iter().any(|path| cwd.join(path).exists())
    }

    pub(super) fn read_prefix(&self, word: &str, base: Option<&Path>, limit: usize) -> PrefixRead {
        let word = word.to_owned();
        let base = base.map(Path::to_path_buf);
        self.read_prefix_with(PREFIX_READ_TIMEOUT, move || {
            read_prefix_now(&word, base.as_deref(), limit)
        })
    }

    pub(super) fn read_prefix_with(
        &self,
        timeout: Duration,
        read: impl FnOnce() -> PrefixRead + Send + 'static,
    ) -> PrefixRead {
        self.prefix_reads.read_with(timeout, read)
    }

    pub(super) fn checkout_root(&self, path: &Path) -> Option<PathBuf> {
        probes::checkout_root(path)
    }

    pub(super) fn git_common_dir(&self, path: &Path) -> Option<PathBuf> {
        probes::git_common_dir(path)
    }

    pub(super) fn run_git(
        &self,
        cwd: &Path,
        args: &[OsString],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<GitOutput, GitChildError> {
        git_child::run_git(cwd, args, stdin, timeout)
    }

    pub(super) fn validated_patch_bytes(&self, root: &Path, operand: &Path) -> LocalProof<Vec<u8>> {
        #[cfg(test)]
        if let Some(proofs) = &self.proofs {
            return (proofs._patch)(root, operand);
        }
        let _ = (root, operand);
        LocalProof::Unproven
    }

    pub(super) fn uv_standalone_proof(&self, directory: &Path) -> LocalProof<()> {
        #[cfg(test)]
        if let Some(proofs) = &self.proofs {
            return (proofs._uv)(directory);
        }
        let _ = directory;
        LocalProof::Unproven
    }
}
