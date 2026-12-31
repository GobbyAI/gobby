use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, Dev, FileType, fstat, unlinkat};

use super::fs::{self, Entries, Identity};
use super::{Clock, Finding, age};

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;

const QUIET_SECONDS: i64 = 24 * 60 * 60;
const BUDGET: u64 = 8 * 1024 * 1024 * 1024;
const LINK: &str = "symbolic link, not followed";

pub(super) fn sweep(root: &Path, checkouts: &[PathBuf], now: Clock, apply: bool) -> Vec<Finding> {
    if root.is_symlink() {
        return vec![Finding::new(root, "refused", 0, LINK)];
    }
    let live: HashSet<_> = checkouts
        .iter()
        .map(|checkout| crate::nodes::agents::sandbox::checkout_component(checkout))
        .collect();
    let mut findings = Vec::new();
    for project in children(&root.join("cargo-target-v2")) {
        if let Some(problem) = refused_kind(&project) {
            findings.push(Finding::new(&project, "refused", 0, problem));
            continue;
        }
        collect(&project, &live, now, apply, &mut findings);
    }
    collect(
        &root.join("sandbox/cargo-target"),
        &live,
        now,
        apply,
        &mut findings,
    );
    findings
}

pub(super) fn legacy(home: &Path) -> Option<Finding> {
    let path = home.join("cache/cargo-target");
    let fd = fs::open_dir(&path).ok()?;
    fs::names(&fd).ok()?.is_empty().then(|| {
        Finding::new(
            &path,
            "legacy-empty",
            0,
            "empty legacy shared target; remove by hand",
        )
    })
}

fn children(path: &Path) -> Vec<PathBuf> {
    fs::open_dir(path)
        .and_then(|fd| fs::names(&fd))
        .unwrap_or_default()
        .into_iter()
        .map(|name| path.join(name))
        .collect()
}

fn refused_kind(path: &Path) -> Option<&'static str> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => Some(LINK),
        Ok(meta) if meta.is_dir() => None,
        _ => Some("not a directory"),
    }
}

fn collect(
    parent_path: &Path,
    live: &HashSet<String>,
    now: Clock,
    apply: bool,
    findings: &mut Vec<Finding>,
) {
    let Ok(parent) = fs::open_dir(parent_path) else {
        return;
    };
    let Ok(names) = fs::names(&parent) else {
        return;
    };
    for name in names {
        let path = parent_path.join(&name);
        match fs::stat(&parent, &name).map(|info| fs::kind(&info)) {
            Ok(FileType::Directory) => (),
            Ok(FileType::Symlink) => {
                findings.push(Finding::new(&path, "refused", 0, LINK));
                continue;
            }
            _ => {
                findings.push(Finding::new(&path, "refused", 0, "not a directory"));
                continue;
            }
        }
        let owned = name
            .to_str()
            .is_some_and(|name| live.contains(name.strip_suffix("-agent").unwrap_or(name)));
        if owned {
            findings.push(Finding::new(&path, "keep-live", 0, ""));
            trim(&path, now, apply, findings);
            continue;
        }
        let mut size = 0;
        let result = (|| -> Result<&str> {
            let fd = fs::child_dir(&parent, &name)?;
            let root = Identity::new(&fstat(&fd)?);
            let mut newest = root.mtime;
            let mut entries = Entries::from([(Vec::new(), root)]);
            scan(
                &fd,
                &mut Vec::new(),
                &mut entries,
                &mut newest,
                &mut size,
                root.inode.0,
            )?;
            if age(now, newest) < QUIET_SECONDS {
                return Ok("keep-recent");
            }
            if apply {
                let mounts = super::mounts::read()?;
                ensure!(
                    !mounts.iter().any(|mount| mount.starts_with(&path)),
                    "Cargo cache contains a mount point"
                );
                fs::remove_tree(&path, &parent, &name, &fd, &entries, |_| false)?;
                Ok("removed")
            } else {
                Ok("would-remove")
            }
        })();
        findings.push(match result {
            Ok(action) => Finding::new(&path, action, size, ""),
            Err(error) => Finding::new(&path, "refused", size, error.to_string()),
        });
    }
}

fn scan(
    fd: &OwnedFd,
    prefix: &mut Vec<OsString>,
    entries: &mut Entries,
    newest: &mut (i64, u32),
    size: &mut u64,
    device: Dev,
) -> Result<()> {
    for name in fs::names(fd)? {
        let info = fs::stat(fd, &name)?;
        let id = Identity::new(&info);
        ensure!(
            id.inode.0 == device,
            "Cargo cache crosses a device boundary"
        );
        *newest = (*newest).max(id.mtime);
        prefix.push(name.clone());
        entries.insert(prefix.clone(), id);
        if fs::kind(&info) == FileType::Directory {
            let child = fs::verified_child(fd, &name, id)?;
            scan(&child, prefix, entries, newest, size, device)?;
        } else {
            *size = size.saturating_add(id.size);
        }
        prefix.pop();
    }
    Ok(())
}

fn hash(name: &OsStr) -> Option<&str> {
    let (stem, hash) = name.to_str()?.rsplit_once('-')?;
    (!stem.is_empty()
        && hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hash)
}

fn test_hashes(profile: &OwnedFd) -> Result<HashSet<String>> {
    let Ok(fingerprints) = fs::child_dir(profile, OsStr::new(".fingerprint")) else {
        return Ok(HashSet::new());
    };
    let mut hashes = HashSet::new();
    for name in fs::names(&fingerprints)? {
        if let Some(hash) = hash(&name)
            && let Ok(unit) = fs::child_dir(&fingerprints, &name)
            && fs::names(&unit)?
                .iter()
                .any(|file| file.as_encoded_bytes().starts_with(b"test-"))
        {
            hashes.insert(hash.to_owned());
        }
    }
    Ok(hashes)
}

fn trim(tree: &Path, now: Clock, apply: bool, findings: &mut Vec<Finding>) {
    for profile in ["debug", "release"] {
        let path = tree.join(profile).join("deps");
        if tree.is_symlink() || tree.join(profile).is_symlink() || path.is_symlink() {
            findings.push(Finding::new(&path, "refused", 0, LINK));
            continue;
        }
        let Ok(dir) = fs::open_dir(&tree.join(profile)) else {
            continue;
        };
        let Ok(deps) = fs::child_dir(&dir, OsStr::new("deps")) else {
            continue;
        };
        if let Err(error) = trim_profile(&dir, &deps, &path, now, apply, findings) {
            findings.push(Finding::new(&path, "refused", 0, error.to_string()));
        }
    }
}

fn trim_profile(
    profile: &OwnedFd,
    deps: &OwnedFd,
    path: &Path,
    now: Clock,
    apply: bool,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let hashes = test_hashes(profile)?;
    let mut candidates = Vec::new();
    let mut total = 0u64;
    for name in fs::names(deps)? {
        if !hash(&name).is_some_and(|hash| hashes.contains(hash)) {
            continue;
        }
        let info = fs::stat(deps, &name)?;
        if fs::kind(&info) == FileType::RegularFile && info.st_mode & 0o111 != 0 {
            let id = Identity::new(&info);
            total = total.saturating_add(id.size);
            candidates.push((id.mtime, id.size, name, id));
        }
    }
    candidates.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    for (mtime, size, name, id) in candidates {
        if total <= BUDGET {
            break;
        }
        let mut detail = String::new();
        let action = if age(now, mtime) < QUIET_SECONDS {
            "keep-recent"
        } else if !apply {
            "would-remove"
        } else {
            match remove_executable(deps, path, &name, id) {
                Ok(()) => "removed",
                Err(error) => {
                    detail = error.to_string();
                    "refused"
                }
            }
        };
        if matches!(action, "removed" | "would-remove") {
            total -= size;
        }
        findings.push(Finding::new(&path.join(name), action, size, detail));
    }
    Ok(())
}

fn remove_executable(deps: &OwnedFd, path: &Path, name: &OsStr, id: Identity) -> Result<()> {
    let current = fs::open_dir(path)?;
    ensure!(
        Identity::new(&fstat(&current)?).inode == Identity::new(&fstat(deps)?).inode
            && Identity::new(&fs::stat(deps, name)?) == id,
        "Cargo executable changed before removal"
    );
    unlinkat(deps, name, AtFlags::empty())?;
    Ok(())
}
