use std::collections::HashSet;
use std::ffi::{CStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use uuid::Uuid;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const NANOS_PER_SECOND: i128 = 1_000_000_000;

struct References {
    paths: HashSet<PathBuf>,
    fallback_names: HashSet<OsString>,
}

impl References {
    fn collect(paths: Vec<String>) -> Self {
        let mut references = Self {
            paths: HashSet::new(),
            fallback_names: HashSet::new(),
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        for raw in paths {
            let path = Path::new(&raw);
            let normalized = super::expand_user(&raw, home.as_deref())
                .and_then(|path| std::fs::canonicalize(path).ok());
            match normalized {
                Some(resolved) => {
                    references.paths.insert(resolved);
                }
                None => {
                    if let Some(name) = path.file_name() {
                        references.fallback_names.insert(name.to_owned());
                    }
                    references.paths.insert(path.to_owned());
                }
            }
        }
        references
    }

    fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
            || path
                .file_name()
                .is_some_and(|name| self.fallback_names.contains(name))
    }
}

struct Sweep {
    references: References,
    owner: u32,
    cutoff_nanos: i128,
    remaining: usize,
    files: usize,
}

/// Sweep against a fresh snapshot from [`super::referenced_attachment_paths`].
/// A late native publication points at a newly written snapshot and its message was timestamped
/// before capture. Both the snapshot and message expire at the same cutoff.
pub fn sweep_orphan_files(
    storage: &Path,
    cutoff: DateTime<Utc>,
    limit: usize,
    paths: Vec<String>,
) -> io::Result<usize> {
    let (Some(home), Some(name)) = (storage.parent(), storage.file_name()) else {
        return Ok(0);
    };
    let owner = rustix::process::geteuid().as_raw();
    let Some(home) = owned_directory(fs::open(home, DIRECTORY, Mode::empty()), owner)? else {
        return Ok(0);
    };
    let Some(root) = owned_directory(fs::openat(&home, name, DIRECTORY, Mode::empty()), owner)?
    else {
        return Ok(0);
    };
    let root_path = std::fs::canonicalize(storage)?;
    let named_root = fs::statat(&home, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !same_entry(&fs::fstat(&root)?, &named_root) {
        return Ok(0);
    }
    let mut sweep = Sweep {
        references: References::collect(paths),
        owner,
        cutoff_nanos: i128::from(cutoff.timestamp()) * NANOS_PER_SECOND
            + i128::from(cutoff.timestamp_subsec_nanos()),
        remaining: limit,
        files: 0,
    };
    sweep.directory(&root, &root_path, true)?;
    Ok(sweep.files)
}

impl Sweep {
    fn directory(&mut self, dir: &File, path: &Path, is_root: bool) -> io::Result<()> {
        for entry in Dir::read_from(dir)? {
            if self.remaining == 0 {
                break;
            }
            let entry = entry?;
            let name = entry.file_name();
            let Ok(text) = name.to_str() else { continue };
            if matches!(text, "." | "..") {
                continue;
            }
            let absolute = path.join(text);
            let Some(stat) = entry_stat(dir, name)? else {
                continue;
            };
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile if self.is_old(&stat) => {
                    if !self.references.contains(&absolute)
                        && unlink_if_present(dir, name, AtFlags::empty())?
                    {
                        self.remaining -= 1;
                        self.files += 1;
                    }
                }
                FileType::Directory if is_root && Uuid::parse_str(text).is_ok() => {
                    self.staging(dir, name, &absolute, &stat)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn staging(&mut self, parent: &File, name: &CStr, path: &Path, stat: &Stat) -> io::Result<()> {
        let Some(dir) = owned_directory(
            fs::openat(parent, name, DIRECTORY, Mode::empty()),
            self.owner,
        )?
        else {
            return Ok(());
        };
        let opened = fs::fstat(&dir)?;
        if !same_entry(&opened, stat) || opened.st_dev != fs::fstat(parent)?.st_dev {
            return Ok(());
        }
        self.directory(&dir, path, false)?;
        if self.remaining > 0
            && entry_stat(parent, name)?
                .is_some_and(|current| same_entry(&opened, &current) && self.is_old(&current))
            && !self.references.contains(path)
            && unlink_if_present(parent, name, AtFlags::REMOVEDIR)?
        {
            self.remaining -= 1;
        }
        Ok(())
    }

    fn is_old(&self, stat: &Stat) -> bool {
        i128::from(stat.st_mtime) * NANOS_PER_SECOND + i128::from(stat.st_mtime_nsec)
            < self.cutoff_nanos
    }
}

fn owned_directory(fd: Result<rustix::fd::OwnedFd, Errno>, owner: u32) -> io::Result<Option<File>> {
    match fd {
        Ok(fd) => {
            let stat = fs::fstat(&fd)?;
            Ok((stat.st_uid == owner && stat.st_mode & 0o022 == 0).then(|| File::from(fd)))
        }
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn entry_stat(dir: &File, name: &CStr) -> io::Result<Option<Stat>> {
    match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn same_entry(left: &Stat, right: &Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn unlink_if_present(dir: &File, name: &CStr, flags: AtFlags) -> io::Result<bool> {
    match fs::unlinkat(dir, name, flags) {
        Ok(()) => Ok(true),
        Err(Errno::NOENT | Errno::NOTEMPTY | Errno::EXIST) => Ok(false),
        Err(error) => Err(error.into()),
    }
}
