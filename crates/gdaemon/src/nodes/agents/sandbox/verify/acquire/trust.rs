use anyhow::{Context, Result, ensure};
use gobby_core::held_directory;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const MAX_SYMLINKS: usize = 40;
const MAX_NPM_ENTRIES: usize = 65_536;
const MAX_NPM_DEPTH: usize = 64;
const MAX_PACKAGE_METADATA_BYTES: u64 = 1024 * 1024;

pub(super) fn find_absolute_tool(search: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(search)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| {
            !matches!(fs::symlink_metadata(candidate), Err(err) if err.kind() == io::ErrorKind::NotFound)
        })
}

/// Create the install directory below a trusted path and hold it, writing nothing if refused.
pub(super) fn admit_install_parent(parent: &Path) -> Result<File> {
    let existing = parent
        .ancestors()
        .find(|path| {
            !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
        })
        .context("managed SRT install root is invalid")?;
    resolve_trusted(existing).context("managed SRT install directory is not trusted")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .context("create managed SRT install directory")?;
    let held =
        held_directory::open(parent).context("managed SRT install directory is not trusted")?;
    resolve_trusted(parent).context("managed SRT install directory is not trusted")?;
    Ok(held)
}

pub(super) fn admit_node(candidate: &Path) -> Result<PathBuf> {
    let node =
        resolve_trusted(candidate).context("managed SRT Node.js executable is not trusted")?;
    let metadata = fs::metadata(&node)?;
    ensure!(
        metadata.is_file() && metadata.mode() & 0o111 != 0,
        "managed SRT Node.js executable is not trusted"
    );
    Ok(node)
}

pub(super) fn admit_npm(candidate: &Path) -> Result<PathBuf> {
    let entry = resolve_trusted(candidate).context("managed SRT npm entry point is not trusted")?;
    let bin = entry
        .parent()
        .context("managed SRT npm entry point is not trusted")?;
    ensure!(
        entry.file_name() == Some(OsStr::new("npm-cli.js"))
            && bin.file_name() == Some(OsStr::new("bin"))
            && fs::metadata(&entry)?.is_file(),
        "managed SRT npm entry point is not trusted"
    );
    let package = bin
        .parent()
        .context("managed SRT npm distribution is not trusted")?;
    verify_distribution(package).context("managed SRT npm distribution is not trusted")?;
    Ok(entry)
}

fn resolve_trusted(candidate: &Path) -> Result<PathBuf> {
    ensure!(candidate.is_absolute(), "tool path must be absolute");
    let mut path = PathBuf::from("/");
    check_entry(&path, &fs::symlink_metadata(&path)?, false)?;
    let mut pending = candidate
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect::<VecDeque<_>>();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == "/" {
            path = PathBuf::from("/");
            continue;
        }
        if part == ".." {
            path.pop();
            continue;
        }
        let entry = path.join(part);
        let metadata = fs::symlink_metadata(&entry)?;
        check_entry(&entry, &metadata, !pending.is_empty())?;
        if metadata.is_symlink() {
            links += 1;
            ensure!(links <= MAX_SYMLINKS, "too many links in the tool path");
            for part in fs::read_link(&entry)?.components().rev() {
                pending.push_front(part.as_os_str().to_owned());
            }
        } else {
            ensure!(
                pending.is_empty() || metadata.is_dir(),
                "non-directory in the tool path"
            );
            path = entry;
        }
    }
    check_entry(&path, &fs::symlink_metadata(&path)?, false)?;
    Ok(path)
}

fn check_entry(path: &Path, metadata: &Metadata, ancestor: bool) -> Result<()> {
    // SAFETY: geteuid has no arguments or caller obligations.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        metadata.uid() == 0 || metadata.uid() == owner,
        "untrusted owner at {}",
        path.display()
    );
    if metadata.is_symlink() {
        // Trust the name's protected parent and owner, then check the target separately.
        return Ok(());
    }
    let sticky_ancestor =
        ancestor && metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
    ensure!(
        (metadata.is_file() || metadata.is_dir())
            && (sticky_ancestor || metadata.mode() & 0o022 == 0),
        "untrusted file type or permissions at {}",
        path.display()
    );
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::OpenOptionsExt;

        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let opened = file.metadata()?;
        ensure!(
            opened.dev() == metadata.dev() && opened.ino() == metadata.ino(),
            "tool path changed during admission"
        );
        ensure!(
            !gobby_core::held_directory::acl_allows_write(file.as_fd())?,
            "writable ACL at {}",
            path.display()
        );
    }
    Ok(())
}

fn verify_distribution(package: &Path) -> Result<()> {
    let mut budget = MAX_NPM_ENTRIES;
    verify_tree(package, &mut budget)?;
    let manifest = resolve_trusted(&package.join("package.json"))?;
    ensure!(
        manifest.starts_with(package) && fs::metadata(&manifest)?.is_file(),
        "invalid npm package metadata path"
    );
    let mut contents = Vec::new();
    fs::File::open(manifest)?
        .take(MAX_PACKAGE_METADATA_BYTES + 1)
        .read_to_end(&mut contents)?;
    ensure!(
        (contents.len() as u64) <= MAX_PACKAGE_METADATA_BYTES,
        "npm package metadata is too large"
    );
    let metadata: serde_json::Value = serde_json::from_slice(&contents)?;
    ensure!(
        metadata.get("name").and_then(serde_json::Value::as_str) == Some("npm"),
        "invalid npm package name"
    );

    // Node searches ancestor node_modules directories and skips duplicate node_modules components.
    for parent in package
        .ancestors()
        .skip(1)
        .filter(|parent| parent.file_name() != Some(OsStr::new("node_modules")))
    {
        let lookup = parent.join("node_modules");
        match fs::symlink_metadata(&lookup) {
            Ok(metadata) if metadata.is_dir() => verify_tree(&lookup, &mut budget)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ensure!(
                    fs::symlink_metadata(parent)?.mode() & 0o022 == 0,
                    "an npm lookup root can be created beneath {}",
                    parent.display()
                );
            }
            Err(error) => return Err(error.into()),
            Ok(_) => anyhow::bail!("unverified npm lookup root at {}", lookup.display()),
        }
    }
    Ok(())
}

fn verify_tree(root: &Path, budget: &mut usize) -> Result<()> {
    let mut pending = vec![(root.to_path_buf(), 0)];
    while let Some((path, depth)) = pending.pop() {
        ensure!(
            depth <= MAX_NPM_DEPTH && *budget > 0,
            "npm distribution exceeds admission limits"
        );
        *budget -= 1;
        let metadata = fs::symlink_metadata(&path)?;
        check_entry(&path, &metadata, false)?;
        if metadata.is_symlink() {
            let target = resolve_trusted(&path)?;
            ensure!(
                target.starts_with(root),
                "npm link leaves its verified lookup root"
            );
        } else if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                ensure!(
                    pending.len() < *budget,
                    "npm distribution exceeds admission limits"
                );
                pending.push((entry?.path(), depth + 1));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture_home() -> io::Result<tempfile::TempDir> {
        // Keep lookup ancestors outside the shared sticky temporary directory.
        tempfile::tempdir_in(std::env::current_dir()?)
    }

    fn linked_npm(home: &Path) -> io::Result<(PathBuf, PathBuf, PathBuf)> {
        let package = home.join("lib/node_modules/npm");
        fs::create_dir_all(package.join("bin"))?;
        fs::create_dir(package.join("lib"))?;
        fs::write(package.join("package.json"), r#"{"name":"npm"}"#)?;
        let entry = package.join("bin/npm-cli.js");
        fs::write(&entry, "#!/usr/bin/env node\nrequire('../lib/cli.js')\n")?;
        let module = package.join("lib/cli.js");
        fs::write(&module, "'use strict';\n")?;
        fs::create_dir(home.join("bin"))?;
        let launcher = home.join("bin/npm");
        symlink("../lib/node_modules/npm/bin/npm-cli.js", &launcher)?;
        Ok((launcher, entry, module))
    }

    #[test]
    fn denies_node_writable_by_other_accounts() -> io::Result<()> {
        let home = fixture_home()?;
        let node = home.path().join("node");
        fs::write(&node, [])?;
        fs::set_permissions(&node, fs::Permissions::from_mode(0o722))?;

        assert!(admit_node(&node).is_err(), "admitted writable Node");
        Ok(())
    }

    #[test]
    fn denies_npm_shell_launcher() -> io::Result<()> {
        let home = fixture_home()?;
        let npm = home.path().join("npm");
        fs::write(&npm, "#!/bin/sh\nexit 64\n")?;
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o700))?;

        assert!(admit_npm(&npm).is_err(), "admitted an npm shell launcher");
        Ok(())
    }

    #[test]
    fn denies_writable_module_in_linked_npm_distribution() -> io::Result<()> {
        let home = fixture_home()?;
        let (npm, _, module) = linked_npm(home.path())?;
        fs::set_permissions(module, fs::Permissions::from_mode(0o622))?;

        assert!(admit_npm(&npm).is_err(), "admitted a writable npm module");
        Ok(())
    }

    #[test]
    fn admits_trusted_relative_npm_link() -> Result<()> {
        let home = fixture_home()?;
        let (npm, entry, _) = linked_npm(home.path())?;

        assert_eq!(admit_npm(&npm)?, fs::canonicalize(entry)?);
        Ok(())
    }
}
