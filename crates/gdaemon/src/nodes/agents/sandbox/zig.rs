//! The run's Zig system directory (`src/gobby/agents/zig_packages.py` and
//! `sandbox_policy.py::_prepare_zig_system_dir`). A fetch-disabled `zig build --system <dir>`
//! of the vendored libghostty-vt resolves packages by id, so every machine package is made an
//! extracted directory in the run's cache: extracted packages are mirrored as real directories
//! of entry links, tarballs reuse the main checkout's vendored extraction or are unpacked by
//! `zig_tar`, and every non-lazy pin of the vendored manifest must resolve.

use std::{
    io,
    path::{Path, PathBuf},
};

/// The package directory under a Zig cache root.
pub(super) const ZIG_PACKAGES: &str = "p";

/// `materialize_zig_packages`: true only when every source package resolved to a usable
/// directory and every non-lazy pin of `manifest`, nested included, is in the mirror. Each
/// failure is passed to `report` with Python's wording.
pub(super) fn materialize_zig_packages(
    _source: &Path,
    _cache_root: &Path,
    _vendored_zig_pkg: Option<&Path>,
    _manifest: Option<&Path>,
    _report: &mut dyn FnMut(String),
) -> io::Result<bool> {
    // Red stub: inert until the green ports the mirror.
    Ok(true)
}

/// `_prepare_zig_system_dir`: the run's `LIBGHOSTTY_VT_ZIG_SYSTEM_DIR`, present only when the
/// workspace vendors libghostty-vt, the machine cache exists and the mirror is complete. A
/// linked worktree reuses its main checkout's vendored extractions.
pub(super) fn prepare_zig_system_dir(
    _workspace: &Path,
    _machine_packages: &Path,
    _cache_root: &Path,
    _report: &mut dyn FnMut(String),
) -> Option<PathBuf> {
    // Red stub: inert until the green ports the system directory.
    None
}

#[cfg(test)]
#[path = "zig/tests.rs"]
mod tests;
