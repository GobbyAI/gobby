//! The hub's own disk, read for a hub-local delivery.

#[cfg(unix)]
pub(super) mod changes;
/// The private copy needs Unix descriptors, so no other platform has an answer.
#[cfg(not(unix))]
pub(super) mod changes {
    use std::time::Instant;

    use super::{GitChildError, GitOutput};
    use crate::engine::CheckoutChanges;

    pub async fn local_changed_paths(
        _: &str,
        _: CheckoutChanges<'_>,
        _: Instant,
    ) -> Result<GitOutput, GitChildError> {
        Err(GitChildError::SpawnFailed)
    }

    pub async fn local_conflicted_paths(_: &str, _: Instant) -> Result<GitOutput, GitChildError> {
        Err(GitChildError::SpawnFailed)
    }

    pub(in crate::seams) fn wait(
        _: impl Future<Output = Result<GitOutput, GitChildError>> + Send,
    ) -> Result<GitOutput, GitChildError> {
        Err(GitChildError::SpawnFailed)
    }
}
mod prefix;
mod probes;
mod uv;
mod validated_patch;

use super::checkout::LocalProof;
use gobby_core::deployment::LinkUnresolved;
use gobby_core::git_child::{self, GitChildError, GitOutput};
use prefix::{PREFIX_READ_TIMEOUT, PrefixReads, read_prefix_now};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) use prefix::PrefixRead;

#[cfg(any(test, feature = "test-support"))]
impl LocalCheckout {
    /// A checkout whose Git calls go to `run` in place of `git_child::run_git`.
    pub fn with_git_runner(
        run: impl Fn(&Path, &[OsString], Option<&[u8]>, Duration) -> Result<GitOutput, GitChildError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            git_runner: Some(std::sync::Arc::new(run)),
            ..Self::default()
        }
    }
}

/// A stand-in for `git_child::run_git`: `(cwd, args, stdin, timeout)`.
#[cfg(any(test, feature = "test-support"))]
type GitRunner = std::sync::Arc<
    dyn Fn(&Path, &[OsString], Option<&[u8]>, Duration) -> Result<GitOutput, GitChildError>
        + Send
        + Sync
        + 'static,
>;

/// Reads of the hub's checkout. One value serves the process, so prefix reads parked
/// by an earlier delivery still count against later ones.
#[derive(Default)]
pub struct LocalCheckout {
    prefix_reads: PrefixReads,
    #[cfg(any(test, feature = "test-support"))]
    prefix_reader: Option<(Duration, PrefixReader)>,
    #[cfg(any(test, feature = "test-support"))]
    git_runner: Option<GitRunner>,
    #[cfg(any(test, feature = "test-support"))]
    apply_reads: Option<ApplyReads>,
    #[cfg(test)]
    proofs: Option<TestProofs>,
}

/// Stand-ins for the two hub reads a checked `git apply` makes: the checkout root of a
/// path, and the patch read `(root, operand, read limit, require single link)`.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct ApplyReads {
    pub checkout_root: CheckoutRootRead,
    pub patch_bytes: PatchBytesRead,
}

/// A stand-in for the checkout-root read of a path.
#[cfg(any(test, feature = "test-support"))]
pub type CheckoutRootRead = std::sync::Arc<dyn Fn(&Path) -> Option<PathBuf> + Send + Sync>;

/// A stand-in for the checked patch read: `(root, operand, read limit, single link)`.
#[cfg(any(test, feature = "test-support"))]
pub type PatchBytesRead =
    std::sync::Arc<dyn Fn(&Path, &Path, usize, bool) -> LocalProof<Vec<u8>> + Send + Sync>;

#[cfg(any(test, feature = "test-support"))]
impl LocalCheckout {
    /// A checkout whose checkout-root and checked patch reads go to `reads`, given the
    /// production read limit and link rule, so a test pins the exact read requested.
    pub fn with_apply_reads(reads: ApplyReads) -> Self {
        Self {
            apply_reads: Some(reads),
            ..Self::default()
        }
    }
}

/// A stand-in for the hub's prefix read body: `(word, base, limit)`.
#[cfg(any(test, feature = "test-support"))]
type PrefixReader =
    std::sync::Arc<dyn Fn(&str, Option<&Path>, usize) -> PrefixRead + Send + Sync + 'static>;

#[cfg(any(test, feature = "test-support"))]
impl LocalCheckout {
    /// A checkout whose prefix reads run `read` in place of the disk read, under the real
    /// worker admission, parking and the given deadline, so a test can stage a timed-out
    /// or parked read deterministically.
    pub fn with_prefix_reader(
        timeout: Duration,
        read: impl Fn(&str, Option<&Path>, usize) -> Option<(PathBuf, Vec<u8>)> + Send + Sync + 'static,
    ) -> Self {
        Self {
            prefix_reader: Some((timeout, std::sync::Arc::new(read))),
            ..Self::default()
        }
    }
}

/// Stand-ins for the checked patch read and the UV proof.
#[cfg(test)]
pub(crate) struct TestProofs {
    pub(crate) _patch: fn(&Path, &Path) -> LocalProof<Vec<u8>>,
    pub(crate) _uv: fn(&Path) -> LocalProof<()>,
}

#[cfg(test)]
impl LocalCheckout {
    pub(crate) fn with_test_proofs(proofs: TestProofs) -> Self {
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
        #[cfg(any(test, feature = "test-support"))]
        if let Some((timeout, read)) = &self.prefix_reader {
            let read = std::sync::Arc::clone(read);
            return self.read_prefix_with(*timeout, move || read(&word, base.as_deref(), limit));
        }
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

    pub(super) fn resolve_tool_path(
        &self,
        path: &str,
        cwd: Option<&Path>,
    ) -> Result<Option<PathBuf>, LinkUnresolved> {
        probes::resolve_tool_path(path, cwd)
    }

    pub(super) fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    pub(super) fn enterable(&self, path: &Path) -> bool {
        probes::enterable(path)
    }

    /// `Path(path).resolve()`, which is non-strict, refusing a link Python keeps unresolved.
    pub(super) fn resolve(&self, path: &Path) -> Result<PathBuf, LinkUnresolved> {
        probes::resolve_lenient(path)
    }

    /// The nearest enclosing checkout, including for a missing path within it.
    pub fn checkout_root(&self, path: &Path) -> Option<PathBuf> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(reads) = &self.apply_reads {
            return (reads.checkout_root)(path);
        }
        probes::checkout_root(path)
    }

    pub(super) fn project_root(&self, cwd: &Path) -> Result<Option<PathBuf>, LinkUnresolved> {
        probes::project_root(cwd)
    }

    /// Resolve the checkout's common Git metadata directory without running Git.
    pub fn git_common_dir(&self, path: &Path) -> Result<Option<PathBuf>, LinkUnresolved> {
        probes::git_common_dir(path)
    }

    pub(super) fn run_git(
        &self,
        cwd: &Path,
        args: &[OsString],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<GitOutput, GitChildError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(run) = &self.git_runner {
            return run(cwd, args, stdin, timeout);
        }
        git_child::run_git_without_fetching(cwd, args, stdin, timeout)
    }

    pub(super) fn validated_patch_bytes(&self, root: &Path, operand: &Path) -> LocalProof<Vec<u8>> {
        #[cfg(test)]
        if let Some(proofs) = &self.proofs {
            return (proofs._patch)(root, operand);
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(reads) = &self.apply_reads {
            let (limit, single_link) = (
                validated_patch::READ_LIMIT,
                validated_patch::REQUIRE_SINGLE_LINK,
            );
            return (reads.patch_bytes)(root, operand, limit, single_link);
        }
        validated_patch::validated_patch_bytes(root, operand)
    }

    pub(super) fn uv_standalone_proof(&self, directory: &Path) -> LocalProof<()> {
        #[cfg(test)]
        if let Some(proofs) = &self.proofs {
            return (proofs._uv)(directory);
        }
        uv::standalone_proof(directory)
    }

    pub(super) fn uv_project_ancestry_absent(&self, directory: &Path) -> LocalProof<()> {
        for ancestor in directory.ancestors() {
            match std::fs::symlink_metadata(ancestor.join("pyproject.toml")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return LocalProof::Unproven,
            }
        }
        LocalProof::Proven(())
    }
}
