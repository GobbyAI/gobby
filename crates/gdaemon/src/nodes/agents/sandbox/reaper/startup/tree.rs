use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, openat, renameat_with,
    statat, unlinkat,
};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::AsFd;
use uuid::Uuid;

use super::current_uid;

const MAX_DEPTH: usize = 128;

pub(super) struct Walk<'a> {
    entries: &'a mut usize,
    still_owned: &'a dyn Fn() -> bool,
    pub(super) removed_bytes: u64,
}

impl<'a> Walk<'a> {
    pub(super) fn new(entries: &'a mut usize, still_owned: &'a dyn Fn() -> bool) -> Self {
        Self {
            entries,
            still_owned,
            removed_bytes: 0,
        }
    }

    pub(super) fn check_ownership(&self) -> io::Result<()> {
        if !(self.still_owned)() {
            return Err(io::Error::other("sandbox cleanup ownership changed"));
        }
        Ok(())
    }

    fn charge(&mut self) -> io::Result<()> {
        *self.entries = self
            .entries
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("sandbox startup tree work limit reached"))?;
        self.check_ownership()
    }

    pub(super) fn prune(&mut self, root: impl AsFd, keep: &[&[&str]]) -> io::Result<()> {
        self.charge()?;
        let root = root.as_fd();
        self.walk(root, keep, &fstat(root)?, 0)
    }

    fn walk(
        &mut self,
        directory: impl AsFd,
        keep: &[&[&str]],
        stat: &Stat,
        depth: usize,
    ) -> io::Result<()> {
        if depth == MAX_DEPTH || stat.st_uid != current_uid() {
            return Err(io::Error::other(
                "sandbox startup tree exceeds depth or ownership boundary",
            ));
        }
        let directory = directory.as_fd();
        let mut names = Vec::<CString>::new();
        for entry in Dir::read_from(directory)? {
            let entry = entry?;
            if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
                self.charge()?;
                names.push(entry.file_name().to_owned());
            }
        }
        if stat.st_mode & 0o700 != 0o700 {
            self.check_ownership()?;
            fchmod(
                directory,
                Mode::from_raw_mode((stat.st_mode & 0o777) | 0o700),
            )?;
        }
        for name in &names {
            let below: Vec<&[&str]> = keep
                .iter()
                .filter_map(|path| {
                    let (head, tail) = path.split_first()?;
                    (head.as_bytes() == name.to_bytes()).then_some(tail)
                })
                .collect();
            if !below.iter().any(|rest| rest.is_empty()) {
                self.remove_entry(directory, name, &below, stat, depth)?;
            }
        }
        Ok(())
    }

    fn remove_entry(
        &mut self,
        directory: impl AsFd,
        name: &CStr,
        keep: &[&[&str]],
        parent: &Stat,
        depth: usize,
    ) -> io::Result<()> {
        let directory = directory.as_fd();
        let entry = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if entry.st_dev != parent.st_dev {
            return Err(io::Error::other(
                "sandbox startup tree crosses a filesystem boundary",
            ));
        }
        if FileType::from_raw_mode(entry.st_mode) == FileType::Directory {
            let child = openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            same_entry(&entry, &fstat(&child)?)?;
            self.walk(&child, keep, &entry, depth + 1)?;
            if keep.is_empty() {
                self.check_ownership()?;
                same_entry(&entry, &statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?)?;
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
                self.count_bytes(&entry);
            }
        } else if keep.is_empty() {
            self.check_ownership()?;
            same_entry(&entry, &statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?)?;
            unlinkat(directory, name, AtFlags::empty())?;
            self.count_bytes(&entry);
        } else {
            return Err(io::Error::other("sandbox exec subtree parent changed"));
        }
        Ok(())
    }

    pub(super) fn remove_empty_root(
        &mut self,
        parent: impl AsFd,
        name: &str,
        identity: &Stat,
    ) -> io::Result<()> {
        self.check_ownership()?;
        let parent = parent.as_fd();
        same_entry(identity, &statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?)?;
        // Verify the entry moved by the atomic rename before removing it. Restore without
        // overwriting a newly published root if the old name changed during the operation.
        let captured = format!(".startup-reap-{}", Uuid::new_v4());
        renameat_with(
            parent,
            name,
            parent,
            captured.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        let result = statat(parent, captured.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)
            .and_then(|stat| same_entry(identity, &stat))
            .and_then(|()| {
                unlinkat(parent, captured.as_str(), AtFlags::REMOVEDIR).map_err(io::Error::from)
            });
        if let Err(error) = result {
            renameat_with(
                parent,
                captured.as_str(),
                parent,
                name,
                RenameFlags::NOREPLACE,
            )
            .map_err(|restore| {
                io::Error::other(format!("{error}; restore {captured} to {name}: {restore}"))
            })?;
            return Err(error);
        }
        self.count_bytes(identity);
        Ok(())
    }

    fn count_bytes(&mut self, stat: &Stat) {
        self.removed_bytes = self
            .removed_bytes
            .saturating_add(u64::try_from(stat.st_size).unwrap_or(0));
    }
}

pub(super) fn same_entry(expected: &Stat, live: &Stat) -> io::Result<()> {
    if expected.st_dev != live.st_dev || expected.st_ino != live.st_ino {
        return Err(io::Error::other("sandbox startup entry changed"));
    }
    Ok(())
}
