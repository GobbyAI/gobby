//! Native cache operations on owner-admitted handles. The stage and lock have different share
//! contracts so the stage can be renamed while a lock remains bound to its directory entry.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt as _;
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, READ_CONTROL,
};

use super::super::Identity;
use super::super::windows_grammar::split_root;
use super::nt::{self, DIRECTORY_ACCESS, SHARE_ALL, SHARE_NO_DELETE};
use crate::windows_security::cache_authority::{CacheAuthority, require_cache_authority};
use crate::windows_security::{OwnerOnlySecurity, verify_owner_only};

/// An admitted local cache directory, retaining each pinned ancestor.
#[derive(Clone, Debug)]
pub struct WindowsCacheDir(Arc<Directory>);

#[derive(Debug)]
struct Directory {
    handle: OwnedHandle,
    identity: Identity,
    parent: Option<WindowsCacheDir>,
    path: PathBuf,
    home: PathBuf,
    share: u32,
}

/// An unpublished private directory with an exclusive-create handle that carries DELETE.
pub struct WindowsCacheStage {
    directory: Option<WindowsCacheDir>,
    entries: BTreeMap<Vec<OsString>, Created>,
}

struct Created {
    identity: Identity,
    directory: bool,
}

/// Check a literal local Windows filename component before any native name conversion.
pub fn cache_component(name: &OsStr) -> io::Result<()> {
    let name = name.to_str().ok_or(ErrorKind::InvalidInput)?;
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(*prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
        || device
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn entry(name: &OsStr) -> io::Result<Vec<u16>> {
    cache_component(name)?;
    nt::entry_name(name)
}

fn validate_local_path(path: &Path) -> io::Result<()> {
    let raw = path.to_str().ok_or(ErrorKind::InvalidInput)?;
    let local = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let (drive, path_body) = local.split_at_checked(3).ok_or(ErrorKind::InvalidInput)?;
    let drive = drive.as_bytes();
    if !drive[0].is_ascii_alphabetic() || drive[1..] != *b":\\" || path_body.is_empty() {
        return Err(ErrorKind::InvalidInput.into());
    }
    for part in path_body
        .strip_suffix('\\')
        .unwrap_or(path_body)
        .split('\\')
    {
        entry(OsStr::new(part))?;
    }
    Ok(())
}

fn invalid_identity() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "Windows cache object identity changed",
    )
}

fn admit(
    handle: &OwnedHandle,
    directory: bool,
    mode: CacheAuthority,
    volume: Option<Identity>,
) -> io::Result<Identity> {
    let info = nt::info(handle)?;
    if info.is_reparse() || info.is_directory() != directory || (!directory && info.links != 1) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "untrusted Windows cache object",
        ));
    }
    if volume.is_some_and(|volume| !info.identity.same_volume(&volume)) {
        return Err(invalid_identity());
    }
    require_cache_authority(handle, mode)?;
    Ok(info.identity)
}

fn new_private(
    parent: &WindowsCacheDir,
    name: &[u16],
    access: u32,
    share: u32,
    options: u32,
) -> io::Result<OwnedHandle> {
    let security = OwnerOnlySecurity::for_process_user()?;
    let handle = nt::open_at_with_security(
        &parent.0.handle,
        name,
        access | READ_CONTROL,
        share,
        FILE_CREATE,
        options,
        Some(&security),
    )?;
    verify_owner_only(&handle)?;
    Ok(handle)
}

impl WindowsCacheDir {
    /// Validate the original local path before any standard path operation can normalize it.
    pub fn validate_path(path: &Path) -> io::Result<()> {
        validate_local_path(path)
    }

    /// Walk to the existing configured home without following any reparse point.
    pub fn hold_home(path: &Path) -> io::Result<Self> {
        Self::validate_path(path)?;
        let (prefix, names) = split_root(&nt::full_path(path)?).ok_or(ErrorKind::InvalidInput)?;
        let handle = nt::open_cache_prefix(&prefix)?;
        let identity = admit(&handle, true, CacheAuthority::Ancestor, None)?;
        let mut current = Self(Arc::new(Directory {
            handle,
            identity,
            parent: None,
            path: PathBuf::from(OsString::from_wide(&prefix)),
            home: path.to_path_buf(),
            share: SHARE_NO_DELETE,
        }));
        for (index, name) in names.iter().enumerate() {
            let mode = if index + 1 == names.len() {
                CacheAuthority::OwnedCache
            } else {
                CacheAuthority::Ancestor
            };
            current = current.open_directory(name, mode)?;
        }
        Ok(current)
    }

    fn open_directory(&self, name: &[u16], mode: CacheAuthority) -> io::Result<Self> {
        let handle = nt::open_at(
            &self.0.handle,
            name,
            DIRECTORY_ACCESS | READ_CONTROL,
            SHARE_NO_DELETE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        self.child_directory(name, handle, mode, SHARE_NO_DELETE)
    }

    fn child_directory(
        &self,
        name: &[u16],
        handle: OwnedHandle,
        mode: CacheAuthority,
        share: u32,
    ) -> io::Result<Self> {
        let identity = admit(&handle, true, mode, Some(self.0.identity))?;
        Ok(Self(Arc::new(Directory {
            handle,
            identity,
            parent: Some(self.clone()),
            path: self.0.path.join(OsString::from_wide(name)),
            home: self.0.home.clone(),
            share,
        })))
    }

    pub fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        let name = entry(name)?;
        let child = self.open_directory(&name, CacheAuthority::OwnedCache)?;
        nt::require_exact_leaf(&child.0.handle, &name)?;
        Ok(child)
    }

    pub fn open_or_create_child(&self, name: &OsStr) -> io::Result<Self> {
        match self.open_child(name) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match self.create_directory(name, DIRECTORY_ACCESS, SHARE_NO_DELETE) {
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => self.open_child(name),
                    result => result,
                }
            }
            result => result,
        }
    }

    fn create_directory(&self, name: &OsStr, access: u32, share: u32) -> io::Result<Self> {
        let name = entry(name)?;
        let handle = new_private(self, &name, access, share, FILE_DIRECTORY_FILE)?;
        self.child_directory(&name, handle, CacheAuthority::OwnedCache, share)
    }

    /// Opens or exclusively creates the stable sidecar with read/write but no delete sharing.
    pub fn open_or_create_lock(&self, name: &OsStr) -> io::Result<File> {
        let name = entry(name)?;
        let access = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
        let handle = match self.open_file_handle(&name, access, SHARE_NO_DELETE) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match new_private(
                    self,
                    &name,
                    access,
                    SHARE_NO_DELETE,
                    FILE_NON_DIRECTORY_FILE,
                ) {
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        self.open_file_handle(&name, access, SHARE_NO_DELETE)?
                    }
                    result => result?,
                }
            }
            result => result?,
        };
        admit(
            &handle,
            false,
            CacheAuthority::OwnedCache,
            Some(self.0.identity),
        )?;
        Ok(File::from(handle))
    }

    fn open_file_handle(&self, name: &[u16], access: u32, share: u32) -> io::Result<OwnedHandle> {
        nt::open_at(
            &self.0.handle,
            name,
            access | READ_CONTROL,
            share,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        )
    }

    pub fn open_file(&self, name: &OsStr) -> io::Result<File> {
        let handle = self.open_file_handle(&entry(name)?, FILE_GENERIC_READ, SHARE_NO_DELETE)?;
        admit(
            &handle,
            false,
            CacheAuthority::OwnedCache,
            Some(self.0.identity),
        )?;
        Ok(File::from(handle))
    }

    pub fn begin_stage(&self, name: &OsStr) -> io::Result<WindowsCacheStage> {
        let directory = self.create_directory(name, DIRECTORY_ACCESS | DELETE, SHARE_ALL)?;
        Ok(WindowsCacheStage {
            directory: Some(directory),
            entries: BTreeMap::new(),
        })
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let mut listing = nt::Listing::open(&self.0.handle)?;
        let mut names = Vec::new();
        while let Some(name) = listing.next_name()? {
            names.push(name);
        }
        Ok(names)
    }

    /// Flush through a writable handle reopened from this exact directory.
    pub fn sync(&self) -> io::Result<()> {
        let writable = nt::open_at(
            &self.0.handle,
            &[],
            FILE_GENERIC_WRITE | READ_CONTROL,
            self.0.share,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        let identity = admit(
            &writable,
            true,
            CacheAuthority::OwnedCache,
            Some(self.0.identity),
        )?;
        require_identity(self.0.identity, identity)?;
        nt::flush(&writable)
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }

    pub fn root_identity(&self) -> Identity {
        self.0.identity
    }

    /// Rewalk and compare the full path against the live admitted chain.
    pub fn verify_path(&self) -> io::Result<()> {
        let mut reopened = Self::hold_home(&self.0.home)?;
        let relative = self
            .path()
            .strip_prefix(reopened.path())
            .map_err(|_| invalid_identity())?;
        for name in relative.iter() {
            reopened = reopened.open_child(name)?;
        }
        let mut expected = Some(self);
        let mut actual = Some(&reopened);
        while let (Some(left), Some(right)) = (expected, actual) {
            require_identity(left.root_identity(), right.root_identity())?;
            expected = left.0.parent.as_ref();
            actual = right.0.parent.as_ref();
        }
        if expected.is_some() || actual.is_some() {
            return Err(invalid_identity());
        }
        Ok(())
    }
}

fn require_identity(expected: Identity, actual: Identity) -> io::Result<()> {
    if expected != actual {
        return Err(invalid_identity());
    }
    Ok(())
}

impl WindowsCacheStage {
    fn root(&self) -> &WindowsCacheDir {
        self.directory.as_ref().expect("unpublished stage")
    }

    fn at(&self, path: &[OsString]) -> io::Result<WindowsCacheDir> {
        let mut dir = self.root().clone();
        for (index, name) in path.iter().enumerate() {
            dir = dir.open_child(name)?;
            let expected = self
                .entries
                .get(&path[..=index])
                .ok_or_else(invalid_identity)?;
            require_identity(expected.identity, dir.root_identity())?;
        }
        Ok(dir)
    }

    fn entry_parent(&self, parts: &[OsString]) -> io::Result<(WindowsCacheDir, OsString)> {
        let (name, parent) = parts.split_last().ok_or(ErrorKind::InvalidInput)?;
        Ok((self.at(parent)?, name.clone()))
    }

    pub fn create_child(&mut self, parts: &[OsString]) -> io::Result<()> {
        let (parent, name) = self.entry_parent(parts)?;
        let child = parent.create_directory(&name, DIRECTORY_ACCESS, SHARE_NO_DELETE)?;
        self.entries.insert(
            parts.to_vec(),
            Created {
                identity: child.root_identity(),
                directory: true,
            },
        );
        Ok(())
    }

    pub fn create_file(&mut self, parts: &[OsString]) -> io::Result<File> {
        let (parent, name) = self.entry_parent(parts)?;
        let handle = new_private(
            &parent,
            &entry(&name)?,
            FILE_GENERIC_WRITE,
            SHARE_NO_DELETE,
            FILE_NON_DIRECTORY_FILE,
        )?;
        let identity = admit(
            &handle,
            false,
            CacheAuthority::OwnedCache,
            Some(parent.root_identity()),
        )?;
        self.entries.insert(
            parts.to_vec(),
            Created {
                identity,
                directory: false,
            },
        );
        Ok(File::from(handle))
    }

    pub fn open_file(&self, parts: &[OsString]) -> io::Result<File> {
        let (parent, name) = self.entry_parent(parts)?;
        let handle = parent.open_file_handle(&entry(&name)?, FILE_GENERIC_READ, SHARE_NO_DELETE)?;
        let identity = admit(
            &handle,
            false,
            CacheAuthority::OwnedCache,
            Some(parent.root_identity()),
        )?;
        let expected = self.entries.get(parts).ok_or_else(invalid_identity)?;
        require_identity(expected.identity, identity)?;
        Ok(File::from(handle))
    }

    pub fn names(&self, path: &[OsString]) -> io::Result<Vec<OsString>> {
        self.at(path)?.names()
    }

    pub fn sync(&self) -> io::Result<()> {
        for (path, _) in self
            .entries
            .iter()
            .rev()
            .filter(|(_, entry)| entry.directory)
        {
            self.at(path)?.sync()?;
        }
        self.root().sync()
    }

    /// Publish the original verified stage by its handle and reopen the same object pinned.
    pub fn publish_into(self, name: &OsStr) -> io::Result<WindowsCacheDir> {
        self.publish_checked(name, WindowsCacheDir::sync, |identity, pinned| {
            require_identity(identity, pinned.root_identity())
        })
    }

    fn publish_checked(
        mut self,
        name: &OsStr,
        flush_parent: impl FnOnce(&WindowsCacheDir) -> io::Result<()>,
        check: impl FnOnce(Identity, &WindowsCacheDir) -> io::Result<()>,
    ) -> io::Result<WindowsCacheDir> {
        self.sync()?;
        let stage = self.root();
        let parent = stage.0.parent.as_ref().expect("stage parent").clone();
        let identity = admit(
            &stage.0.handle,
            true,
            CacheAuthority::OwnedCache,
            Some(parent.root_identity()),
        )?;
        require_identity(stage.root_identity(), identity)?;
        nt::rename(
            &stage.0.handle,
            Some(&parent.0.handle),
            &entry(name)?,
            false,
        )?;
        // The stage is published now; even a failed flush or identity check must leave it intact.
        drop(self.directory.take());
        flush_parent(&parent).map_err(io::Error::other)?;
        let published = parent.open_child(name).map_err(io::Error::other)?;
        check(identity, &published)?;
        Ok(published)
    }

    fn discard(&mut self) -> io::Result<()> {
        for (path, created) in self.entries.iter().rev() {
            let (parent, name) = self.entry_parent(path)?;
            let options = if created.directory {
                FILE_DIRECTORY_FILE
            } else {
                FILE_NON_DIRECTORY_FILE
            };
            let handle = nt::open_at(
                &parent.0.handle,
                &entry(&name)?,
                DELETE | READ_CONTROL,
                SHARE_NO_DELETE,
                FILE_OPEN,
                options,
            )?;
            let identity = admit(
                &handle,
                created.directory,
                CacheAuthority::OwnedCache,
                Some(parent.root_identity()),
            )?;
            require_identity(created.identity, identity)?;
            nt::delete(&handle)?;
        }
        nt::delete(&self.root().0.handle)?;
        self.directory.take();
        Ok(())
    }
}

impl Drop for WindowsCacheStage {
    fn drop(&mut self) {
        if self.directory.is_some()
            && let Err(error) = self.discard()
        {
            log::warn!(
                "Retained Windows cache stage {}: {error}",
                self.root().path().display()
            );
        }
    }
}

#[cfg(test)]
mod tests;
