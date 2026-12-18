use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::Kind;

const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

#[derive(Clone)]
pub(super) struct Held {
    path: PathBuf,
    // Deny write and delete sharing on each directory so its name and reparse
    // state stay pinned while the filesystem uses a child path.
    owners: Vec<Arc<File>>,
}

impl Held {
    pub(super) fn root(path: &Path) -> io::Result<Self> {
        let ancestors: Vec<_> = path.ancestors().collect();
        let owners = ancestors
            .into_iter()
            .rev()
            .map(open_directory)
            .collect::<io::Result<_>>()?;
        Ok(Self {
            path: path.to_path_buf(),
            owners,
        })
    }

    pub(super) fn duplicate(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    pub(super) fn child(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.path.join(name);
        let child = open_directory(&path)?;
        let mut owners = self.owners.clone();
        owners.push(child);
        Ok(Self { path, owners })
    }

    pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        fs::create_dir(self.path.join(name))
    }

    pub(super) fn kind(&self, name: &OsStr) -> io::Result<Kind> {
        let metadata = fs::symlink_metadata(self.path.join(name))?;
        Ok(if reparse_point(&metadata) {
            Kind::Link
        } else if metadata.is_dir() {
            Kind::Directory
        } else if metadata.is_file() {
            Kind::File
        } else {
            Kind::Other
        })
    }

    pub(super) fn open_file(&self, name: &OsStr) -> io::Result<File> {
        self.open_entry(name, OpenOptions::new().read(true))
    }

    pub(super) fn open_append(&self, name: &OsStr) -> io::Result<File> {
        self.open_entry(
            name,
            OpenOptions::new().read(true).append(true).create(true),
        )
    }

    pub(super) fn symlink(&self, target: &Path, name: &OsStr) -> io::Result<()> {
        std::os::windows::fs::symlink_dir(target, self.path.join(name))
    }

    pub(super) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        fs::read_link(self.path.join(name))
    }

    fn open_entry(&self, name: &OsStr, options: &mut OpenOptions) -> io::Result<File> {
        let file = options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join(name))?;
        if reparse_point(&file.metadata()?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "provider file became a reparse point",
            ));
        }
        Ok(file)
    }

    pub(super) fn create_file(&self, name: &OsStr) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))
    }

    pub(super) fn rename(&self, source: &OsStr, destination: &OsStr) -> io::Result<()> {
        fs::rename(self.path.join(source), self.path.join(destination))
    }

    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        fs::remove_file(self.path.join(name))
    }
}

fn open_directory(path: &Path) -> io::Result<Arc<File>> {
    let held = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = held.metadata()?;
    if !metadata.is_dir() || reparse_point(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "provider directory identity changed",
        ));
    }
    Ok(Arc::new(held))
}

fn reparse_point(metadata: &fs::Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}
