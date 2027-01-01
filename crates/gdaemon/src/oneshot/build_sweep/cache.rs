use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, Dev, FileType, fstat, unlinkat};

use super::fs::{self, Entries, Identity};
use super::hub::Inputs;
use super::workspace::unoccupied;
use super::{Clock, Finding, age};
use crate::nodes::agents::sandbox::{checkout_component, checkout_component_for_canonical};

const QUIET_SECONDS: i64 = 24 * 60 * 60;
const BUDGET: u64 = 8 * 1024 * 1024 * 1024;
const LINK: &str = "symbolic link, not followed";

pub(super) async fn sweep(inputs: &Inputs, now: Clock, apply: bool) -> Result<Vec<Finding>> {
    let root = &inputs.root;
    if root.is_symlink() {
        return Ok(vec![Finding::new(root, "refused", 0, LINK)]);
    }
    let live = ownership_keys(&inputs.checkouts, &inputs.cwd)?;
    let sweep = Sweep {
        inputs,
        live,
        now,
        apply,
    };
    let mut findings = Vec::new();
    for project in children(&root.join("cargo-target-v2")) {
        if let Some(problem) = refused_kind(&project) {
            findings.push(Finding::new(&project, "refused", 0, problem));
            continue;
        }
        sweep.collect(&project, &mut findings).await;
    }
    sweep
        .collect(&root.join("sandbox/cargo-target"), &mut findings)
        .await;
    Ok(findings)
}

fn ownership_keys(checkouts: &[PathBuf], cwd: &Path) -> Result<HashSet<String>> {
    let mut live = HashSet::new();
    for checkout in checkouts {
        live.insert(checkout_component(checkout));
        let path = python_checkout(checkout, cwd)
            .map_err(|_| anyhow::anyhow!("registered checkout ownership could not be resolved"))?;
        live.insert(checkout_component_for_canonical(&path));
    }
    Ok(live)
}

// Python expands the home and follows each link before applying subsequent `..` components.
fn python_checkout(path: &Path, cwd: &Path) -> Result<PathBuf> {
    let expanded = if path.as_os_str().as_encoded_bytes().starts_with(b"~") {
        gobby_core::python_gobby_home(Some(path.as_os_str()))?
    } else {
        path.to_owned()
    };
    let absolute = cwd.join(expanded);
    ensure!(
        absolute.is_absolute(),
        "checkout path must resolve from an absolute directory"
    );
    let mut pending: VecDeque<_> = absolute
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect();
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == "/" {
            resolved = PathBuf::from("/");
        } else if part == ".." {
            resolved.pop();
        } else if part != "." {
            let candidate = resolved.join(part);
            match std::fs::read_link(&candidate) {
                Ok(destination) => {
                    links += 1;
                    ensure!(links <= 256, "checkout symlink chain could not be resolved");
                    for part in destination.components().rev() {
                        pending.push_front(part.as_os_str().to_owned());
                    }
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                        || error.raw_os_error()
                            == Some(rustix::io::Errno::INVAL.raw_os_error()) =>
                {
                    resolved = candidate;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(resolved)
}

fn owned(live: &HashSet<String>, name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| live.contains(name.strip_suffix("-agent").unwrap_or(name)))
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

struct Sweep<'a> {
    inputs: &'a Inputs,
    live: HashSet<String>,
    now: Clock,
    apply: bool,
}

impl Sweep<'_> {
    async fn collect(&self, parent_path: &Path, findings: &mut Vec<Finding>) {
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
            if owned(&self.live, &name) {
                findings.push(Finding::new(&path, "keep-live", 0, ""));
                trim(&path, self, findings).await;
                continue;
            }
            let mut size = 0;
            let result = async {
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
                if age(self.now, newest) < QUIET_SECONDS {
                    return Ok::<_, anyhow::Error>("keep-recent");
                }
                if self.apply {
                    drop(fd);
                    self.remove_cache_tree(&parent, &name, &path, &entries)
                        .await?;
                    Ok("removed")
                } else {
                    Ok("would-remove")
                }
            }
            .await;
            findings.push(match result {
                Ok(action) => Finding::new(&path, action, size, ""),
                Err(error) => Finding::new(&path, "refused", size, error.to_string()),
            });
        }
    }

    async fn confirm_ownership(&self, tree: &Path, was_owned: bool) -> Result<()> {
        let name = tree
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("Cargo cache has no name"))?;
        let current = ownership_keys(&self.inputs.current_checkouts().await?, &self.inputs.cwd)?;
        ensure!(
            owned(&current, name) == was_owned,
            "Cargo cache checkout ownership changed"
        );
        Ok(())
    }

    async fn remove_cache_tree(
        &self,
        parent: &OwnedFd,
        name: &OsStr,
        path: &Path,
        entries: &Entries,
    ) -> Result<()> {
        let mut locks = Vec::new();
        for (entry, expected) in entries {
            if let Some((lock, prefix)) = entry
                .split_last()
                .filter(|(name, _)| fs::profile_lock(name))
            {
                let dir = fs::open_dir(&path.join(prefix.iter().collect::<PathBuf>()))?;
                locks.push(fs::lock_profile(&dir, lock, *expected)?);
            }
        }
        let mounts = super::mounts::read()?;
        ensure!(
            !mounts.iter().any(|mount| mount.starts_with(path)),
            "Cargo cache contains a mount point"
        );
        {
            let fd = fs::child_dir(parent, name)?;
            let root = Identity::new(&fstat(&fd)?);
            let mut newest = root.mtime;
            let mut current = Entries::from([(Vec::new(), root)]);
            let mut current_size = 0;
            scan(
                &fd,
                &mut Vec::new(),
                &mut current,
                &mut newest,
                &mut current_size,
                root.inode.0,
            )?;
            ensure!(
                &current == entries,
                "Cargo cache changed during activity checks"
            );
            ensure!(
                age(self.now, newest) >= QUIET_SECONDS,
                "Cargo cache is no longer quiet"
            );
        }
        ensure!(
            unoccupied(path, true, &locks).await,
            "Cargo cache is in use or open files could not be checked"
        );
        self.confirm_ownership(path, false).await?;
        let fd = fs::child_dir(parent, name)?;
        fs::remove_tree(path, parent, name, &fd, entries, fs::profile_lock)?;
        drop(locks);
        Ok(())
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

async fn trim(tree: &Path, sweep: &Sweep<'_>, findings: &mut Vec<Finding>) {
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
        if let Err(error) = trim_profile(&dir, &deps, &path, tree, sweep, findings).await {
            findings.push(Finding::new(&path, "refused", 0, error.to_string()));
        }
    }
}

async fn trim_profile(
    profile: &OwnedFd,
    deps: &OwnedFd,
    path: &Path,
    tree: &Path,
    sweep: &Sweep<'_>,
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
        let action = if age(sweep.now, mtime) < QUIET_SECONDS {
            "keep-recent"
        } else if !sweep.apply {
            "would-remove"
        } else {
            match remove_executable(profile, deps, path, &name, id, tree, sweep).await {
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

async fn remove_executable(
    profile: &OwnedFd,
    deps: &OwnedFd,
    path: &Path,
    name: &OsStr,
    id: Identity,
    tree: &Path,
    sweep: &Sweep<'_>,
) -> Result<()> {
    let mut locks = Vec::new();
    for lock in fs::names(profile)?
        .into_iter()
        .filter(|name| fs::profile_lock(name))
    {
        let expected = Identity::new(&fs::stat(profile, &lock)?);
        locks.push(fs::lock_profile(profile, &lock, expected)?);
    }
    ensure!(
        unoccupied(&path.join(name), false, &locks).await,
        "Cargo executable is in use or open files could not be checked"
    );
    sweep.confirm_ownership(tree, true).await?;
    let current = fs::open_dir(path)?;
    ensure!(
        Identity::new(&fstat(&current)?).inode == Identity::new(&fstat(deps)?).inode
            && Identity::new(&fs::stat(deps, name)?) == id,
        "Cargo executable changed before removal"
    );
    unlinkat(deps, name, AtFlags::empty())?;
    drop(locks);
    Ok(())
}
