//! Hold the selected checkout and its Git directories throughout hook I/O.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
#[path = "posix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

pub(super) struct Directory {
    pub(super) path: PathBuf,
    file: File,
}

impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let selected = platform::system_git_path(path)?;
        #[cfg(not(target_os = "macos"))]
        let selected = path;
        let mut components = selected.components();
        let mut start = PathBuf::new();
        if let Some(Component::Prefix(prefix)) = components.clone().next() {
            start.push(prefix.as_os_str());
            let _ = components.next();
        }
        let Some(root @ Component::RootDir) = components.next() else {
            return Err(path_error(path, io::ErrorKind::InvalidInput.into()));
        };
        start.push(root.as_os_str());
        let file = at(&start, platform::directory(&start))?;
        let mut held = vec![Self { path: start, file }];
        for component in components {
            match component {
                Component::Normal(name) => {
                    let parent = held.last().ok_or_else(|| changed(path))?;
                    held.push(parent.child(name)?);
                }
                Component::ParentDir if held.len() > 1 => {
                    drop(held.pop());
                }
                Component::CurDir | Component::ParentDir => {}
                _ => return Err(path_error(path, io::ErrorKind::InvalidInput.into())),
            }
        }
        let current = held.pop().ok_or_else(|| changed(path))?;
        Ok(Self {
            path: path.to_owned(),
            file: current.file,
        })
    }

    fn child(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.path.join(name);
        let file = at(&path, platform::child_directory(&self.file, name))?;
        Ok(Self { path, file })
    }

    fn require_owner(self) -> io::Result<Self> {
        at(&self.path, platform::require_owner(&self.file))?;
        Ok(self)
    }

    pub(super) fn check_owned(&self) -> io::Result<()> {
        self.check()?;
        at(&self.path, platform::require_owner(&self.file))
    }

    pub(super) fn check(&self) -> io::Result<()> {
        let current = Self::open(&self.path)?;
        if platform::id(&current.file)? != platform::id(&self.file)? {
            return Err(changed(&self.path));
        }
        Ok(())
    }

    pub(super) fn read(&self, name: &OsStr) -> io::Result<Option<File>> {
        let path = self.path.join(name);
        let Some(file) = present(at(&path, platform::read_file(&self.file, name)))? else {
            return Ok(None);
        };
        at(&path, platform::require_owner(&file))?;
        Ok(Some(file))
    }

    pub(super) fn require_entry(&self, name: &OsStr, expected: Option<&File>) -> io::Result<()> {
        let current = self.read(name)?;
        if current.as_ref().map(platform::id).transpose()?
            != expected.map(platform::id).transpose()?
        {
            return Err(changed(&self.path.join(name)));
        }
        Ok(())
    }

    pub(super) fn require_contents(
        &self,
        name: &OsStr,
        expected: &File,
        bytes: &[u8],
    ) -> io::Result<()> {
        let path = self.path.join(name);
        let Some(mut current) = self.read(name)? else {
            return Err(changed(&path));
        };
        if platform::id(&current)? != platform::id(expected)? {
            return Err(changed(&path));
        }
        read_expected(&mut current, &path, bytes)
    }

    #[cfg(unix)]
    pub(super) fn require_writable(&self, name: &OsStr, expected: &File) -> io::Result<()> {
        at(
            &self.path.join(name),
            platform::require_writable(&self.file, name, expected),
        )
    }

    pub(super) fn create(&self, name: &OsStr, mode: u32) -> io::Result<File> {
        at(
            &self.path.join(name),
            platform::create_file(&self.file, name, mode),
        )
    }

    pub(super) fn publish(
        &self,
        staged: &File,
        stage_name: &OsStr,
        name: &OsStr,
        original: Option<&File>,
    ) -> io::Result<()> {
        self.require_entry(stage_name, Some(staged))?;
        self.require_entry(name, original)?;
        at(
            &self.path.join(name),
            platform::rename(&self.file, staged, stage_name, name, original.is_some()),
        )
    }

    pub(super) fn remove(&self, name: &OsStr, file: &File) -> io::Result<()> {
        self.require_entry(name, Some(file))?;
        at(
            &self.path.join(name),
            platform::remove(&self.file, name, file),
        )
    }

    pub(super) fn names(&self) -> io::Result<Vec<std::ffi::OsString>> {
        self.check()?;
        #[cfg(unix)]
        let names = at(&self.path, platform::names(&self.file))?;
        // Enumeration supplies names only. Each name is opened relative to the held directory.
        #[cfg(windows)]
        let names = at(&self.path, fs::read_dir(&self.path))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        self.check()?;
        Ok(names)
    }

    #[cfg(windows)]
    pub(super) fn require_no_recovery(&self, name: &str) -> io::Result<()> {
        let recovery = recovery_name(name);
        if self.read(recovery.as_ref())?.is_some() {
            return Err(path_error(
                &self.path.join(recovery),
                io::Error::other("an interrupted hook update has a recovery copy"),
            ));
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn update_with_recovery(
        &self,
        repository: &Repository,
        name: &str,
        expected: &File,
        before: &[u8],
        after: &[u8],
    ) -> io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};

        let path = self.path.join(name);
        let mut original = at(
            &path,
            platform::lock_for_update(&self.file, name.as_ref(), expected),
        )?;
        read_expected(&mut original, &path, before)?;

        let recovery = recovery_name(name);
        let recovery_name = OsStr::new(&recovery);
        let recovery_path = self.path.join(recovery_name);
        let mut snapshot = self.create(recovery_name, 0o600)?;
        let copy = (|| {
            snapshot.write_all(before)?;
            super::metadata::preserve(&original, &snapshot)?;
            snapshot.sync_all()?;
            snapshot.seek(SeekFrom::Start(0))?;
            read_expected(&mut snapshot, &recovery_path, before)
        })();
        if let Err(error) = copy {
            return super::cleanup_failed_write(self, recovery_name, &snapshot, error);
        }
        if let Err(error) = repository.check().and_then(|()| self.check_owned()) {
            return super::cleanup_failed_write(self, recovery_name, &snapshot, error);
        }

        let write = |file: &mut File, contents: &[u8]| {
            file.seek(SeekFrom::Start(0))?;
            file.write_all(contents)?;
            file.set_len(contents.len() as u64)?;
            file.sync_all()?;
            file.seek(SeekFrom::Start(0))?;
            read_expected(file, &path, contents)
        };
        if let Err(error) = write(&mut original, after) {
            if let Err(restore) = write(&mut original, before) {
                return Err(path_error(
                    &path,
                    io::Error::other(format!(
                        "update failed ({error}); recovery failed ({restore}); verified copy at {}",
                        recovery_path.display(),
                    )),
                ));
            }
            return super::cleanup_failed_write(self, recovery_name, &snapshot, error);
        }
        self.remove(recovery_name, &snapshot).map_err(|error| {
            io::Error::other(format!(
                "{} was updated. The verified recovery copy could not be removed: {error}",
                path.display(),
            ))
        })
    }
}

#[cfg(windows)]
fn recovery_name(name: &str) -> String {
    format!(".{name}.gobby-recovery")
}

struct Marker {
    file: File,
    content: String,
}

impl Marker {
    fn read(directory: &Directory, name: &str) -> io::Result<Option<Self>> {
        let Some(mut file) = directory.read(OsStr::new(name))? else {
            return Ok(None);
        };
        let mut content = String::new();
        at(
            &directory.path.join(name),
            file.read_to_string(&mut content),
        )?;
        Ok(Some(Self { file, content }))
    }

    fn check(&self, directory: &Directory, name: &str) -> io::Result<()> {
        let Some(current) = Self::read(directory, name)? else {
            return Err(changed(&directory.path.join(name)));
        };
        if platform::id(&self.file)? != platform::id(&current.file)?
            || self.content != current.content
        {
            return Err(changed(&directory.path.join(name)));
        }
        Ok(())
    }
}

struct Linked {
    common: Directory,
    common_marker: Marker,
    backlink: Marker,
}

pub(super) struct Repository {
    root: Directory,
    own: Directory,
    pointer: Option<Marker>,
    linked: Option<Linked>,
}

impl Repository {
    pub(super) fn open(project_path: &Path) -> io::Result<Option<Self>> {
        // The operator selects this checkout. All repository-controlled pointers below
        // are opened without canonicalizing through arbitrary links.
        let Some(root) = present(at(project_path, fs::canonicalize(project_path)))? else {
            return Ok(None);
        };
        let root = Directory::open(&root)?;
        let repository = if let Ok(own) = root.child(OsStr::new(".git")) {
            Self {
                root,
                own: own.require_owner()?,
                pointer: None,
                linked: None,
            }
        } else {
            let Some(pointer) = Marker::read(&root, ".git")? else {
                return Ok(None);
            };
            let Some(target) = pointer.content.trim().strip_prefix("gitdir:") else {
                return Ok(None);
            };
            let own = Directory::open(&root.path.join(target.trim()))?.require_owner()?;
            let linked = if let Some(common_marker) = Marker::read(&own, "commondir")? {
                let common = Directory::open(&own.path.join(common_marker.content.trim()))?
                    .require_owner()?;
                let backlink = Marker::read(&own, "gitdir")?
                    .ok_or_else(|| changed(&own.path.join("gitdir")))?;
                Some(Linked {
                    common,
                    common_marker,
                    backlink,
                })
            } else {
                // Git's separate-directory format has no backlink. Its owned .git pointer
                // and the owned directory it names are pinned for the entire operation.
                None
            };
            Self {
                root,
                own,
                pointer: Some(pointer),
                linked,
            }
        };
        repository.check()?;
        Ok(Some(repository))
    }

    pub(super) fn check(&self) -> io::Result<()> {
        self.root.check()?;
        self.own.check_owned()?;
        if let Some(pointer) = &self.pointer {
            pointer.check(&self.root, ".git")?;
            if self.linked.is_none() {
                self.own.require_entry(OsStr::new("commondir"), None)?;
            }
        }
        if let Some(linked) = &self.linked {
            linked.common.check_owned()?;
            linked.common_marker.check(&self.own, "commondir")?;
            linked.backlink.check(&self.own, "gitdir")?;
            let link = self.own.path.join(linked.backlink.content.trim());
            let marker_path = self.own.path.join("gitdir");
            let parent = link.parent().ok_or_else(|| changed(&marker_path))?;
            if link.file_name() != Some(OsStr::new(".git"))
                || platform::id(&Directory::open(parent)?.file)? != platform::id(&self.root.file)?
            {
                return Err(changed(&marker_path));
            }
            let name = self
                .own
                .path
                .file_name()
                .ok_or_else(|| changed(&self.own.path.join("commondir")))?;
            let registered = linked
                .common
                .child(OsStr::new("worktrees"))
                .and_then(Directory::require_owner)
                .and_then(|worktrees| worktrees.child(name));
            let registered = at(&self.own.path.join("commondir"), registered)?;
            if platform::id(&registered.file)? != platform::id(&self.own.file)? {
                return Err(changed(&self.own.path.join("commondir")));
            }
        }
        Ok(())
    }

    pub(super) fn hooks(&self, create: bool) -> io::Result<Option<Directory>> {
        let git = self
            .linked
            .as_ref()
            .map_or(&self.own, |linked| &linked.common);
        let name = OsStr::new("hooks");
        if let Some(existing) = present(git.child(name))? {
            return existing.require_owner().map(Some);
        }
        if !create {
            return Ok(None);
        }
        self.check()?;
        match platform::make_child_directory(&git.file, name) {
            Ok(()) => git.child(name)?.require_owner().map(Some),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                git.child(name)?.require_owner().map(Some)
            }
            Err(error) => Err(path_error(&git.path.join(name), error)),
        }
    }
}

fn present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn changed(path: &Path) -> io::Error {
    path_error(
        path,
        io::Error::other("path changed or does not belong to the selected checkout"),
    )
}

fn read_expected(file: &mut File, path: &Path, expected: &[u8]) -> io::Result<()> {
    let mut current = Vec::new();
    at(path, file.read_to_end(&mut current))?;
    if current != expected {
        return Err(path_error(path, io::Error::other("file contents changed")));
    }
    Ok(())
}

pub(super) fn at<T>(path: &Path, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|error| path_error(path, error))
}

fn path_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
