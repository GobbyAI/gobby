//! Checkout Cargo cache removal policy.

#[cfg(unix)]
use crate::nodes::agents::sandbox::{checkout_component, safe_component};
use gobby_core::{
    agent_build::{AGENT_BUILD_ROOT_KEY, validate_build_root},
    postgres_pool::Pool,
};
#[cfg(unix)]
use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, Dir, Mode, OFlags, fchmod, fstat, open, openat, unlinkat},
    io::{Errno, Result},
};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{ffi::OsStr, path::Component};

#[cfg(unix)]
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

// Runs on the blocking removal worker, after Git and while the per-tree lock is held.
// This query uses the existing Tokio runtime without blocking a runtime worker.
pub(crate) fn build_root(home: &Path, pool: &Pool) -> anyhow::Result<PathBuf> {
    let stored = tokio::runtime::Handle::current().block_on(async {
        let conn = pool.get().await?;
        let row = conn
            .query_opt(
                "SELECT value FROM config_store WHERE key = $1",
                &[&AGENT_BUILD_ROOT_KEY],
            )
            .await?;
        let raw = row
            .map(|row| row.try_get::<_, String>("value"))
            .transpose()?;
        Ok::<_, anyhow::Error>(raw)
    })?;
    let value = stored
        .as_deref()
        .map(serde_json::from_str::<Option<String>>)
        .transpose()?
        .flatten();
    let configured = validate_build_root(value.as_deref()).map_err(anyhow::Error::msg)?;
    Ok(configured.unwrap_or_else(|| home.join("cache")))
}

#[cfg(unix)]
pub(crate) fn cleanup_checkout_cargo_target_dir(
    build_root: &Path,
    checkout: &Path,
    project_id: &str,
) -> Option<String> {
    let project =
        build_root
            .join("cargo-target-v2")
            .join(safe_component(project_id, 80, "unknown-project"));
    let sandbox = build_root.join("sandbox/cargo-target");
    let component = checkout_component(checkout);
    let targets = [
        (&project, project.join(&component)),
        (&project, project.join(format!("{component}-agent"))),
        (&sandbox, sandbox.join(&component)),
    ];
    join_cleanup_errors(
        targets
            .iter()
            .filter_map(|(root, target)| remove_target_dir(build_root, root, target)),
    )
}

#[cfg(windows)]
pub(crate) fn cleanup_checkout_cargo_target_dir(
    _build_root: &Path,
    _checkout: &Path,
    _project_id: &str,
) -> Option<String> {
    Some("Cargo target cleanup requires a supported directory ownership proof".to_owned())
}

#[cfg(unix)]
fn target_removal_refusal(
    build_root: &Path,
    cache_root: &Path,
    target: &Path,
    is_symlink: impl Fn(&Path) -> bool,
) -> Option<String> {
    if target.parent() != Some(cache_root)
        || cache_root == build_root
        || !cache_root.starts_with(build_root)
        || !cache_root.strip_prefix(build_root).is_ok_and(|path| {
            path.components()
                .all(|part| matches!(part, Component::Normal(_)))
        })
    {
        return Some(format!(
            "Refusing to remove unguarded Cargo target path: {}",
            target.display()
        ));
    }
    if is_symlink(cache_root) {
        return Some(format!(
            "Refusing to remove Cargo target below symlinked project cache: {}",
            cache_root.display()
        ));
    }
    if is_symlink(target) {
        return Some(format!(
            "Refusing to remove symlinked Cargo target path: {}",
            target.display()
        ));
    }
    None
}

#[cfg(unix)]
fn join_cleanup_errors(errors: impl IntoIterator<Item = String>) -> Option<String> {
    let mut unique = Vec::new();
    for error in errors {
        if !unique.contains(&error) {
            unique.push(error);
        }
    }
    (!unique.is_empty()).then(|| unique.join("; "))
}

#[cfg(unix)]
fn remove_target_dir(build_root: &Path, cache_root: &Path, target: &Path) -> Option<String> {
    if let Some(refusal) = target_removal_refusal(build_root, cache_root, target, Path::is_symlink)
    {
        return Some(refusal);
    }
    match remove_target(build_root, cache_root, target) {
        Ok(()) | Err(Errno::NOENT) => None,
        Err(error) => Some(std::io::Error::from(error).to_string()),
    }
}

#[cfg(unix)]
fn remove_target(build_root: &Path, cache_root: &Path, target: &Path) -> Result<()> {
    let relative = cache_root
        .strip_prefix(build_root)
        .map_err(|_| Errno::INVAL)?;
    let mut parent = open(build_root, DIRECTORY, Mode::empty())?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(Errno::INVAL);
        };
        parent = openat(&parent, name, DIRECTORY, Mode::empty())?;
    }
    let name = target.file_name().ok_or(Errno::INVAL)?;
    match remove_directory(&parent, name) {
        Err(Errno::ACCESS | Errno::PERM) => {
            let directory = openat(&parent, name, DIRECTORY, Mode::empty())?;
            make_directories_writable(&directory)?;
            remove_directory(&parent, name)
        }
        result => result,
    }
}

// The target must be an ordinary directory. Child entries can be files or links;
// clear_entry unlinks them without following links and recurses via descriptors.
#[cfg(unix)]
fn remove_directory(parent: &OwnedFd, name: &OsStr) -> Result<()> {
    let directory = openat(parent, name, DIRECTORY, Mode::empty())?;
    for entry in Dir::read_from(&directory)? {
        let entry = entry?;
        let child = entry.file_name();
        if !matches!(child.to_bytes(), b"." | b"..") {
            super::clear_entry(&directory, child)?;
        }
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR)
}

#[cfg(unix)]
fn make_directories_writable(directory: &OwnedFd) -> Result<()> {
    let mode = Mode::from_raw_mode(fstat(directory)?.st_mode);
    if !mode.contains(Mode::WUSR) {
        fchmod(directory, mode | Mode::WUSR)?;
    }
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let child = entry.file_name();
        if matches!(child.to_bytes(), b"." | b"..") {
            continue;
        }
        match openat(directory, child, DIRECTORY, Mode::empty()) {
            Ok(child) => make_directories_writable(&child)?,
            Err(Errno::NOTDIR | Errno::LOOP | Errno::NOENT) => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "cargo_target/tests.rs"]
mod tests;
