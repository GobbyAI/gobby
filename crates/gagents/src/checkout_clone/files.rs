use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use gobby_core::files_home::{FilesHome, Identity, RelPath};
use gobby_core::held_directory;
use rustix::fs::{Mode, OFlags, mkdirat, openat};
use rustix::io::Errno;

use super::{Failure, outside_root};

const DIRECTORY_MODE: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);

pub(super) struct Destination {
    home: PathBuf,
    project: String,
    root: PathBuf,
    pub(super) path: PathBuf,
}

impl Destination {
    pub(super) fn new(
        home: PathBuf,
        project: String,
        name: &str,
        supplied: Option<&str>,
    ) -> Result<Self, Failure> {
        let root = home.join("clones").join(&project);
        let path = supplied.map_or_else(|| root.join(name), PathBuf::from);
        if !component(OsStr::new(&project))
            || path.parent() != Some(root.as_path())
            || !path.file_name().is_some_and(component)
        {
            return Err(outside_root(&root));
        }
        Ok(Self {
            home,
            project,
            root,
            path,
        })
    }

    // Traverse and create the managed parents through handles. A symlink never participates
    // in the traversal, even if an ancestor is replaced after its name has been checked.
    pub(super) fn reserve(&self) -> Result<Owned, Failure> {
        let refuse = || outside_root(&self.root);
        let home = held_directory::open(&self.home).map_err(|_| refuse())?;
        if !writable_by_owner_only(&home) {
            return Err(refuse());
        }
        let clones = parent(&home, OsStr::new("clones")).map_err(|_| refuse())?;
        if !writable_by_owner_only(&clones) {
            return Err(refuse());
        }
        let project = parent(&clones, OsStr::new(&self.project)).map_err(|_| refuse())?;
        if !held_directory::still_names(&self.home.join("clones"), &clones)
            || !held_directory::still_names(&self.root, &project)
            || !writable_by_owner_only(&project)
        {
            return Err(refuse());
        }
        let name = self.path.file_name().ok_or_else(refuse)?;
        let rel = name
            .to_str()
            .and_then(|name| RelPath::new(name).ok())
            .ok_or_else(refuse)?;
        match mkdirat(&project, name, DIRECTORY_MODE) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                if fs::symlink_metadata(&self.path).is_ok_and(|info| info.is_symlink()) {
                    return Err(refuse());
                }
                return Err(Failure::plain(format!(
                    "Clone failed: Path already exists: {}",
                    self.path.display()
                )));
            }
            Err(_) => {
                return Err(Failure::plain(
                    "Clone failed: could not reserve the directory",
                ));
            }
        }
        let reserved = rustix::fs::statat(&project, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| refuse())?;
        let directory = open(&project, name).map_err(|_| refuse())?;
        let opened = rustix::fs::fstat(&directory).map_err(|_| refuse())?;
        if reserved.st_dev != opened.st_dev || reserved.st_ino != opened.st_ino {
            return Err(refuse());
        }
        let metadata = directory.metadata().map_err(|_| refuse())?;
        let owned = Owned {
            root: self.root.clone(),
            clones,
            parent: project,
            rel,
            identity: Identity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
            directory,
        };
        if !owned.still_names(&self.path) {
            owned.remove();
            return Err(refuse());
        }
        Ok(owned)
    }
}

pub(super) struct Owned {
    root: PathBuf,
    clones: File,
    parent: File,
    rel: RelPath,
    identity: Identity,
    pub(super) directory: File,
}

impl Owned {
    pub(super) fn still_names(&self, path: &Path) -> bool {
        self.root_still_named() && held_directory::still_names(path, &self.directory)
    }

    fn root_still_named(&self) -> bool {
        self.root
            .parent()
            .is_some_and(|clones| held_directory::still_names(clones, &self.clones))
            && held_directory::still_names(&self.root, &self.parent)
    }

    pub(super) fn remove(self) {
        if self.root_still_named()
            && FilesHome::remove_owned_child_tree(&self.root, &self.rel, self.identity).is_err()
        {
            tracing::warn!("Could not clean up the reserved clone directory");
        }
    }
}

fn writable_by_owner_only(directory: &File) -> bool {
    directory.metadata().is_ok_and(|info| {
        info.uid() == rustix::process::geteuid().as_raw() && info.mode() & 0o022 == 0
    })
}

fn component(name: &OsStr) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(part)) if part == name)
        && parts.next().is_none()
}

fn open(parent: &File, name: &OsStr) -> Result<File, Errno> {
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
}

fn parent(directory: &File, name: &OsStr) -> Result<File, io::Error> {
    match open(directory, name) {
        Ok(opened) => Ok(opened),
        Err(Errno::NOENT) => {
            match mkdirat(directory, name, DIRECTORY_MODE) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            open(directory, name).map_err(Into::into)
        }
        Err(error) => Err(error.into()),
    }
}
