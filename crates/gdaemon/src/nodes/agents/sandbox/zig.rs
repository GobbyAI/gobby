//! The run's Zig system directory (`src/gobby/agents/zig_packages.py` and
//! `sandbox_policy.py::_prepare_zig_system_dir`). A fetch-disabled `zig build --system <dir>`
//! of the vendored libghostty-vt resolves packages by id, so every machine package is made an
//! extracted directory in the run's cache: extracted packages are mirrored as real directories
//! of entry links, tarballs reuse the main checkout's vendored extraction or are unpacked by
//! `zig_tar`, and every non-lazy pin of the vendored manifest must resolve.

use super::zig_tar::{ZigTarError, extract_tar_gz};
use regex::Regex;
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use tempfile::{Builder, TempDir};

/// The package directory under a Zig cache root.
pub(super) const ZIG_PACKAGES: &str = "p";
const ZIG_TARBALL_SUFFIX: &str = ".tar.gz";
const REFRESH: &str = "refresh it with scripts/build_vendored_libghostty_vt.sh";

// A manifest's innermost `.{ ... }` groups are its flat per-dependency tables.
static ZON_TABLE: LazyLock<Regex> = LazyLock::new(|| zon_pattern(r"\.\{([^{}]*)\}"));
static ZON_LAZY: LazyLock<Regex> = LazyLock::new(|| zon_pattern(r"\.lazy\s*=\s*true"));
static ZON_HASH: LazyLock<Regex> = LazyLock::new(|| zon_pattern(r#"\.hash\s*=\s*"([^"]+)""#));
static ZON_PATH: LazyLock<Regex> = LazyLock::new(|| zon_pattern(r#"\.path\s*=\s*"([^"]+)""#));

fn zon_pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant ZON pattern compiles")
}

fn vendored_libghostty_vt(checkout: &Path) -> PathBuf {
    checkout
        .join("crates")
        .join("gterminal")
        .join("vendor")
        .join("libghostty-vt")
}

/// `materialize_zig_packages`: true only when every source package resolved to a usable
/// directory and every non-lazy pin of `manifest`, nested included, is in the mirror. Each
/// failure is passed to `report` with Python's wording.
pub(super) fn materialize_zig_packages(
    source: &Path,
    cache_root: &Path,
    vendored_zig_pkg: Option<&Path>,
    manifest: Option<&Path>,
    report: &mut dyn FnMut(String),
) -> io::Result<bool> {
    let packages = cache_root.join(ZIG_PACKAGES);
    fs::create_dir_all(&packages)?;
    let mut entries = fs::read_dir(source)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    if entries.is_empty() {
        // An empty machine cache cannot back a fetch-disabled --system build.
        return Ok(false);
    }
    entries.sort();
    let mut complete = true;
    for entry in &entries {
        let name = entry.file_name().unwrap_or_default();
        let tarball_id = name
            .to_str()
            .and_then(|name| name.strip_suffix(ZIG_TARBALL_SUFFIX));
        let pkgid = tarball_id.map_or(name, OsStr::new);
        let dest = packages.join(pkgid);
        if resolves(&dest) {
            continue;
        }
        let vendored_copy = vendored_zig_pkg.map(|zig_pkg| zig_pkg.join(pkgid));
        match materialize_package(
            entry,
            &dest,
            tarball_id.is_some(),
            vendored_copy.as_deref(),
            cache_root,
        ) {
            Ok(true) => {}
            Ok(false) => {
                report(format!(
                    "zig package cache entry {} is not a directory or tarball",
                    entry.display()
                ));
                complete = false;
            }
            Err(error) => {
                report(format!(
                    "zig package {} could not be materialized: {error}",
                    pkgid.to_string_lossy()
                ));
                complete = false;
            }
        }
    }
    let missing = missing_pins(manifest, &packages)?;
    for pkgid in &missing {
        report(format!(
            "zig package {pkgid} pinned by the vendored libghostty-vt is missing from {}; {REFRESH}",
            source.display()
        ));
    }
    Ok(complete && missing.is_empty())
}

/// One source entry made usable at `dest`; `Ok(false)` when it is neither a directory nor a
/// tarball. A stale `dest` is discarded first.
fn materialize_package(
    entry: &Path,
    dest: &Path,
    tarball: bool,
    vendored_copy: Option<&Path>,
    cache_root: &Path,
) -> Result<bool, ZigTarError> {
    if fs::symlink_metadata(dest).is_ok() {
        discard_package(dest, cache_root)?;
    }
    if entry.is_dir() {
        link_zig_package(entry, dest, cache_root)?;
        return Ok(true);
    }
    if !tarball {
        return Ok(false);
    }
    match vendored_copy.filter(|copy| copy.is_dir()) {
        Some(copy) => link_zig_package(copy, dest, cache_root)?,
        None => extract_zig_package(entry, dest, cache_root)?,
    }
    Ok(true)
}

/// A private staging directory beside the packages, removed on drop unless kept.
fn staging_dir(cache_root: &Path, prefix: &str) -> io::Result<TempDir> {
    Builder::new().prefix(prefix).tempdir_in(cache_root)
}

/// A rename into `dest` failed; a concurrent run that materialized it first is success.
fn settle(error: io::Error, dest: &Path) -> io::Result<()> {
    if dest.is_dir() { Ok(()) } else { Err(error) }
}

/// Unpacks one package tarball into `dest` through a staged sibling directory.
fn extract_zig_package(tarball: &Path, dest: &Path, cache_root: &Path) -> Result<(), ZigTarError> {
    let staging = staging_dir(cache_root, ".zig-pkg-")?;
    extract_tar_gz(tarball, staging.path())?;
    let unpacked = staging.path().join(dest.file_name().unwrap_or_default());
    fs::rename(unpacked, dest).or_else(|error| settle(error, dest))?;
    Ok(())
}

/// Mirrors one extracted package as a real directory of links to its entries. Zig derives a
/// run step's path lexically from the package root, while the kernel resolves each `..` from
/// the root's physical location, so the root itself lives in this cache.
fn link_zig_package(package: &Path, dest: &Path, cache_root: &Path) -> io::Result<()> {
    let mut staging = staging_dir(cache_root, ".zig-pkg-")?;
    for child in fs::read_dir(package)? {
        let child = child?;
        symlink(child.path(), staging.path().join(child.file_name()))?;
    }
    match fs::rename(staging.path(), dest) {
        Ok(()) => {
            // The staging directory is now `dest`.
            staging.disable_cleanup(true);
            Ok(())
        }
        Err(error) => settle(error, dest),
    }
}

/// Whether a materialized package still reaches every entry it mirrors.
fn resolves(package: &Path) -> bool {
    package.is_dir()
        && fs::read_dir(package).is_ok_and(|mut entries| {
            entries.all(|entry| entry.is_ok_and(|entry| entry.path().exists()))
        })
}

/// Moves a stale package aside before deleting it, so no run reads it half removed. Its
/// entries are links into source packages; removal never follows them.
fn discard_package(package: &Path, cache_root: &Path) -> io::Result<()> {
    let trash = staging_dir(cache_root, ".zig-stale-")?;
    match fs::rename(
        package,
        trash.path().join(package.file_name().unwrap_or_default()),
    ) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        // NotFound: a concurrent run discarded it first.
        _ => Ok(()),
    }
}

/// Non-lazy package ids pinned from `manifest` that `packages` cannot resolve. Walks
/// non-lazy path dependencies and each resolved package's own manifest, so a nested pin
/// counts too. A `--system` build resolves a lazy dependency only when build.zig asks for
/// it, so lazy pins are neither required nor walked. No manifest pins nothing.
fn missing_pins(manifest: Option<&Path>, packages: &Path) -> io::Result<Vec<String>> {
    let mut missing: Vec<String> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut pending: Vec<PathBuf> = manifest.map(Path::to_path_buf).into_iter().collect();
    while let Some(zon) = pending.pop() {
        if !zon.is_file() || !seen.insert(zon.clone()) {
            continue;
        }
        let text = fs::read_to_string(&zon)?;
        let dir = zon.parent().unwrap_or(Path::new(""));
        for table in ZON_TABLE.captures_iter(&text) {
            let table = &table[1];
            if ZON_LAZY.is_match(table) {
                continue;
            }
            pending.extend(
                ZON_PATH
                    .captures_iter(table)
                    .map(|path| dir.join(&path[1]).join("build.zig.zon")),
            );
            for pkgid in ZON_HASH.captures_iter(table).map(|hash| hash[1].to_owned()) {
                let package = packages.join(&pkgid);
                if resolves(&package) {
                    pending.push(package.join("build.zig.zon"));
                } else if !missing.contains(&pkgid) {
                    missing.push(pkgid);
                }
            }
        }
    }
    Ok(missing)
}

/// `_prepare_zig_system_dir`: the run's `LIBGHOSTTY_VT_ZIG_SYSTEM_DIR`, present only when the
/// workspace vendors libghostty-vt, the machine cache exists and the mirror is complete. A
/// linked worktree reuses its main checkout's vendored extractions.
pub(super) fn prepare_zig_system_dir(
    workspace: &Path,
    machine_packages: &Path,
    cache_root: &Path,
    report: &mut dyn FnMut(String),
) -> Option<PathBuf> {
    let vendored = vendored_libghostty_vt(workspace);
    if !vendored.is_dir() || !machine_packages.is_dir() {
        return None;
    }
    let checkout = main_checkout(workspace).unwrap_or_else(|| workspace.to_path_buf());
    let zig_pkg = vendored_libghostty_vt(&checkout).join("zig-pkg");
    let manifest = vendored.join("build.zig.zon");
    match materialize_zig_packages(
        machine_packages,
        cache_root,
        Some(&zig_pkg),
        Some(&manifest),
        report,
    ) {
        Ok(true) => Some(cache_root.join(ZIG_PACKAGES)),
        Ok(false) => None,
        Err(error) => {
            report(format!(
                "Failed to prepare the run's Zig package directory: {error}"
            ));
            None
        }
    }
}

/// `linked_worktree_root(path).main_checkout` (`src/gobby/utils/dev.py`). The nearest `.git`
/// entry decides: only a `.git` file whose `gitdir:` names `<main>/.git/worktrees/<name>`
/// is a linked worktree; a `.git` directory, a submodule or no git at all give `None`.
fn main_checkout(path: &Path) -> Option<PathBuf> {
    for candidate in path.ancestors() {
        let git_entry = candidate.join(".git");
        if git_entry.is_dir() {
            return None;
        }
        if !git_entry.is_file() {
            continue;
        }
        let content = fs::read_to_string(&git_entry).ok()?;
        let named = PathBuf::from(content.trim().strip_prefix("gitdir:")?.trim());
        let git_dir = if named.is_absolute() {
            named
        } else {
            let joined = candidate.join(named);
            fs::canonicalize(&joined).unwrap_or(joined)
        };
        let worktrees = git_dir.parent()?;
        let dot_git = worktrees.parent()?;
        if worktrees.file_name()? != "worktrees" || dot_git.file_name()? != ".git" {
            return None;
        }
        return dot_git.parent().map(Path::to_path_buf);
    }
    None
}

#[cfg(test)]
#[path = "zig/tests.rs"]
mod tests;
