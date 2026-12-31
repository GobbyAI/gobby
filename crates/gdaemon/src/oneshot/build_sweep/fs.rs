use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use anyhow::{Result, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, Dev, Dir, FileType, Mode, OFlags, RawMode, Stat};

pub(super) const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
pub(super) const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

pub(super) fn open_dir(path: &Path) -> Result<OwnedFd> {
    ensure!(path.is_absolute(), "build directory must be absolute");
    let mut fd = fs::open("/", DIRECTORY, Mode::empty())?;
    for part in path.components().skip(1) {
        let Component::Normal(name) = part else {
            anyhow::bail!("invalid build directory");
        };
        fd = child_dir(&fd, name)?;
    }
    Ok(fd)
}

pub(super) fn child_dir(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    Ok(fs::openat(parent, name, DIRECTORY, Mode::empty())?)
}

pub(super) fn names(fd: &OwnedFd) -> Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(fd)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(OsStr::from_bytes(bytes).to_owned());
        }
    }
    names.sort();
    Ok(names)
}

pub(super) fn stat(parent: &OwnedFd, name: &OsStr) -> io::Result<Stat> {
    Ok(fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?)
}

pub(super) fn kind(info: &Stat) -> FileType {
    FileType::from_raw_mode(info.st_mode)
}

pub(super) fn read_prefix(parent: &OwnedFd, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    let fd = fs::openat(parent, name, FILE, Mode::empty())?;
    if kind(&fs::fstat(&fd)?) != FileType::RegularFile {
        return Err(io::Error::other("Cargo marker is not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(limit)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Identity {
    pub inode: (Dev, u64),
    mode: RawMode,
    pub size: u64,
    pub mtime: (i64, u32),
    ctime: (i64, u32),
}

impl Identity {
    pub(super) fn new(info: &Stat) -> Self {
        Self {
            inode: (info.st_dev, info.st_ino),
            mode: info.st_mode,
            size: info.st_size.try_into().unwrap_or_default(),
            mtime: (info.st_mtime, info.st_mtime_nsec as u32),
            ctime: (info.st_ctime, info.st_ctime_nsec as u32),
        }
    }

    fn matches_unlink(self, mut current: Self, unlinked: &HashSet<(Dev, u64)>) -> bool {
        if unlinked.contains(&current.inode) {
            current.ctime = self.ctime;
        }
        self == current
    }
}

pub(super) type Entries = BTreeMap<Vec<OsString>, Identity>;

pub(super) fn profile_lock(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock")
    )
}

pub(super) fn lock_profile(parent: &OwnedFd, name: &OsStr, expected: Identity) -> Result<OwnedFd> {
    let fd = fs::openat(parent, name, FILE, Mode::empty())?;
    let current = fs::fstat(&fd)?;
    ensure!(
        kind(&current) == FileType::RegularFile
            && current.st_size == 0
            && Identity::new(&current) == expected,
        "Cargo profile lock changed"
    );
    if let Err(error) = fs::flock(&fd, fs::FlockOperation::NonBlockingLockExclusive) {
        if error == rustix::io::Errno::WOULDBLOCK {
            anyhow::bail!(
                "[Errno {}] Resource temporarily unavailable",
                error.raw_os_error()
            );
        }
        return Err(error.into());
    }
    Ok(fd)
}

pub(super) fn verified_child(parent: &OwnedFd, name: &OsStr, id: Identity) -> Result<OwnedFd> {
    let fd = child_dir(parent, name)?;
    ensure!(
        Identity::new(&fs::fstat(&fd)?) == id,
        "Cargo output changed during discovery"
    );
    Ok(fd)
}

fn same_dir(parent: &OwnedFd, name: &OsStr, fd: &OwnedFd) -> Result<()> {
    let live = stat(parent, name)?;
    ensure!(
        kind(&live) == FileType::Directory
            && Identity::new(&live).inode == Identity::new(&fs::fstat(fd)?).inode,
        "Cargo output directory was replaced"
    );
    Ok(())
}

pub(super) fn remove_tree(
    folder: &Path,
    parent: &OwnedFd,
    name: &OsStr,
    root: &OwnedFd,
    entries: &Entries,
    marker: fn(&OsStr) -> bool,
) -> Result<()> {
    let parent_path = folder
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing build parent"))?;
    let verify_root = || {
        let current = open_dir(parent_path)?;
        ensure!(
            Identity::new(&fs::fstat(&current)?).inode == Identity::new(&fs::fstat(parent)?).inode,
            "Cargo output parent directory was replaced"
        );
        same_dir(&current, name, root)
    };
    ensure!(
        entries.get(&Vec::new()) == Some(&Identity::new(&fs::fstat(root)?)),
        "Cargo output changed before removal"
    );
    let mut remover = Remover {
        folder,
        entries,
        marker,
        verify_root: &verify_root,
        unlinked: HashSet::new(),
    };
    remover.remove(parent, name, root, &mut Vec::new())?;
    verify_root()?;
    same_dir(parent, name, root)?;
    fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

struct Remover<'a> {
    folder: &'a Path,
    entries: &'a Entries,
    marker: fn(&OsStr) -> bool,
    verify_root: &'a dyn Fn() -> Result<()>,
    unlinked: HashSet<(Dev, u64)>,
}

impl Remover<'_> {
    fn remove(
        &mut self,
        parent: &OwnedFd,
        name: &OsStr,
        fd: &OwnedFd,
        prefix: &mut Vec<OsString>,
    ) -> Result<()> {
        let mut children = names(fd)?;
        children.sort_by_key(|name| (self.marker)(name));
        for child in children {
            (self.verify_root)()?;
            same_dir(parent, name, fd)?;
            let current = open_dir(
                &self
                    .folder
                    .join(prefix.iter().collect::<std::path::PathBuf>()),
            )?;
            ensure!(
                Identity::new(&fs::fstat(&current)?).inode == Identity::new(&fs::fstat(fd)?).inode,
                "Cargo output directory was replaced"
            );
            let info = stat(fd, &child)?;
            let id = Identity::new(&info);
            prefix.push(child.clone());
            ensure!(
                self.entries
                    .get(prefix)
                    .is_some_and(|expected| expected.matches_unlink(id, &self.unlinked)),
                "Cargo output changed during removal"
            );
            if kind(&info) == FileType::Directory {
                let sub = verified_child(fd, &child, id)?;
                self.remove(fd, &child, &sub, prefix)?;
                (self.verify_root)()?;
                same_dir(parent, name, fd)?;
                same_dir(fd, &child, &sub)?;
                fs::unlinkat(fd, &child, AtFlags::REMOVEDIR)?;
            } else {
                fs::unlinkat(fd, &child, AtFlags::empty())?;
                if info.st_nlink > 1 {
                    self.unlinked.insert(id.inode);
                }
            }
            prefix.pop();
        }
        Ok(())
    }
}
