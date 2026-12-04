//! Descriptor-relative preflight and publication for maintenance migration.

use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, statat,
    unlinkat,
};
use rustix::io::Errno;
use uuid::Uuid;

use crate::migration::MigrationError;

type Result<T> = std::result::Result<T, MigrationError>;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_DIRECTORY: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const STAGING_PREFIX: &str = ".gobby-migration-";

#[derive(Clone)]
pub(super) struct Directory(Arc<HeldDirectory>);

struct HeldDirectory {
    file: File,
    path: PathBuf,
    parent: Option<(Directory, String)>,
    boundary: bool,
}

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| MigrationError::refusal("root", path.display()))?;
        // Resolve platform aliases above the root, then open without following links.
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        let mut directory = Self(Arc::new(HeldDirectory {
            file: File::from(openat(rustix::fs::CWD, "/", DIRECTORY, Mode::empty())?),
            path: PathBuf::from("/"),
            parent: None,
            boundary: false,
        }));
        for component in parent.components() {
            if let Component::Normal(component) = component {
                let part = component
                    .to_str()
                    .ok_or_else(|| MigrationError::refusal("special", parent.display()))?;
                directory = directory.child(part)?;
            }
        }
        directory.open_child(name, true)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0.path
    }

    fn within(&self, ancestor: &Directory) -> Result<bool> {
        let ancestor = identity(&ancestor.0.file)?;
        let mut current = self;
        loop {
            if ancestor == identity(&current.0.file)? {
                return Ok(true);
            }
            let Some((parent, _)) = &current.0.parent else {
                return Ok(false);
            };
            current = parent;
        }
    }

    pub(super) fn overlaps(&self, other: &Directory) -> Result<bool> {
        Ok(self.within(other)? || other.within(self)?)
    }

    fn child(&self, name: &str) -> Result<Self> {
        self.open_child(name, false)
    }

    fn open_child(&self, name: &str, boundary: bool) -> Result<Self> {
        let file = File::from(openat(&self.0.file, name, DIRECTORY, Mode::empty())?);
        let child = Self(Arc::new(HeldDirectory {
            file,
            path: self.path().join(name),
            parent: Some((self.clone(), name.to_owned())),
            boundary,
        }));
        child.check()?;
        Ok(child)
    }

    pub(super) fn check(&self) -> Result<()> {
        if let Some((parent, name)) = &self.0.parent {
            parent.check()?;
            parent.verify_entry(name, &self.0.file)?;
        }
        Ok(())
    }

    pub(super) fn directory(&self, name: &str) -> Result<Option<Self>> {
        match self.kind(name)? {
            None => Ok(None),
            Some(FileType::Directory) => Ok(Some(self.child(name)?)),
            Some(_) => Err(self.refuse("special", name)),
        }
    }

    pub(super) fn subdirectory(&self, name: &str) -> Result<Option<Self>> {
        match self.kind(name)? {
            Some(FileType::Directory) => Ok(Some(self.child(name)?)),
            _ => Ok(None),
        }
    }

    pub(super) fn restrict(&self) -> Result<()> {
        self.check()?;
        rustix::fs::fchmod(&self.0.file, PRIVATE_DIRECTORY)?;
        self.0.file.sync_all()?;
        Ok(())
    }

    fn kind(&self, name: &str) -> Result<Option<FileType>> {
        match statat(&self.0.file, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => Ok(Some(FileType::Directory)),
                FileType::RegularFile if stat.st_nlink == 1 => Ok(Some(FileType::RegularFile)),
                _ => Err(self.refuse("special", name)),
            },
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn names(&self) -> Result<Vec<String>> {
        self.check()?;
        let fd = openat(&self.0.file, ".", DIRECTORY, Mode::empty())?;
        let mut names = Vec::new();
        for entry in Dir::new(fd)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .to_str()
                .map_err(|_| MigrationError::refusal("special", self.path().display()))?;
            if !matches!(name, "." | "..") {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    pub(super) fn at(&self, path: &str) -> Result<Option<Node>> {
        let (parent, name) = split(path);
        let mut directory = self.clone();
        for part in components(parent) {
            let Some(child) = directory.directory(part)? else {
                return Ok(None);
            };
            directory = child;
        }
        directory.node(name)
    }

    pub(super) fn node(&self, name: &str) -> Result<Option<Node>> {
        let payload = match self.kind(name)? {
            None => return Ok(None),
            Some(FileType::Directory) => {
                let directory = self.child(name)?;
                let children = directory
                    .names()?
                    .into_iter()
                    .map(|child| {
                        directory
                            .node(&child)?
                            .ok_or_else(|| directory.refuse("changed", &child))
                    })
                    .collect::<Result<_>>()?;
                Payload::Directory(directory, children)
            }
            Some(_) => {
                let file = File::from(openat(&self.0.file, name, READ, Mode::empty())?);
                let metadata = self.verify_entry(name, &file)?;
                if !metadata.is_file() {
                    return Err(self.refuse("changed", name));
                }
                Payload::File(file, metadata)
            }
        };
        Ok(Some(Node {
            name: name.to_owned(),
            parent: self.clone(),
            payload,
        }))
    }

    fn verify_entry(&self, name: &str, file: &File) -> Result<Metadata> {
        let path = statat(&self.0.file, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| self.refuse("changed", name))?;
        let held = rustix::fs::fstat(file)?;
        let metadata = file.metadata()?;
        if path.st_dev != held.st_dev
            || path.st_ino != held.st_ino
            || !(metadata.is_dir() || (metadata.is_file() && metadata.nlink() == 1))
        {
            return Err(self.refuse("changed", name));
        }
        Ok(metadata)
    }

    fn ensure(&self, name: &str) -> Result<Self> {
        self.check()?;
        match mkdirat(&self.0.file, name, PRIVATE_DIRECTORY) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let child = self.child(name)?;
        self.0.file.sync_all()?;
        Ok(child)
    }

    pub(super) fn ensure_path(&self, path: &str) -> Result<Self> {
        let mut directory = self.clone();
        for part in components(path) {
            directory = directory.ensure(part)?;
        }
        Ok(directory)
    }

    // A crash can strand staging bytes. Do not interpret a private staging
    // directory as an attachment source on the next invocation.
    pub(super) fn staged(&self, name: &str) -> Result<bool> {
        let Some(suffix) = name.strip_prefix(STAGING_PREFIX) else {
            return Ok(false);
        };
        if Uuid::parse_str(suffix).is_err() {
            return Ok(false);
        }
        let directory = self
            .directory(name)?
            .ok_or_else(|| self.refuse("changed", name))?;
        let meta = directory.0.file.metadata()?;
        if meta.uid() != self.0.file.metadata()?.uid() || meta.mode() & 0o077 != 0 {
            return Err(self.refuse("special", name));
        }
        Ok(true)
    }

    fn stage(&self) -> Result<(String, Self)> {
        let name = format!("{STAGING_PREFIX}{}", Uuid::new_v4());
        self.check()?;
        mkdirat(&self.0.file, name.as_str(), PRIVATE_DIRECTORY)?;
        let stage = self.child(&name)?;
        Ok((name, stage))
    }

    fn durable(&self) -> Result<()> {
        self.check()?;
        self.0.file.sync_all()?;
        if !self.0.boundary
            && let Some((parent, _)) = &self.0.parent
        {
            parent.durable()?;
        }
        Ok(())
    }

    pub(super) fn refuse(&self, code: &'static str, name: &str) -> MigrationError {
        MigrationError::refusal(code, self.path().join(name).display())
    }
}

pub(super) struct Node {
    name: String,
    parent: Directory,
    payload: Payload,
}

enum Payload {
    File(File, Metadata),
    Directory(Directory, Vec<Node>),
}

fn identity(file: &File) -> io::Result<(u64, u64)> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

impl Node {
    pub(super) fn path(&self) -> PathBuf {
        self.parent.path().join(&self.name)
    }

    pub(super) fn len(&self) -> Option<u64> {
        match &self.payload {
            Payload::File(_, metadata) => Some(metadata.len()),
            Payload::Directory(..) => None,
        }
    }

    pub(super) fn overlaps(&self, root: &Directory) -> Result<bool> {
        let path = self.path();
        if path.starts_with(root.path())
            || root.path().starts_with(&path)
            || self.parent.within(root)?
        {
            return Ok(true);
        }
        let Payload::Directory(directory, children) = &self.payload else {
            return Ok(false);
        };
        if root.within(directory)? {
            return Ok(true);
        }
        // Physical aliases from a bind mount can bypass lexical overlap.
        for child in children {
            if child.overlaps(root)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn aliases(&self, other: &Self) -> Result<bool> {
        fn descriptor(node: &Node) -> &File {
            match &node.payload {
                Payload::File(file, _) => file,
                Payload::Directory(directory, _) => &directory.0.file,
            }
        }
        Ok(identity(descriptor(self))? == identity(descriptor(other))?)
    }

    pub(super) fn child_is_directory(&self, name: &str) -> bool {
        match &self.payload {
            Payload::Directory(_, children) => children
                .iter()
                .any(|child| child.name == name && child.len().is_none()),
            Payload::File(..) => false,
        }
    }

    pub(super) fn read(&self) -> Result<Vec<u8>> {
        self.verify()?;
        let Payload::File(file, _) = &self.payload else {
            return Err(self.parent.refuse("special", &self.name));
        };
        let mut file = file;
        let mut bytes = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut bytes)?;
        self.verify()?;
        Ok(bytes)
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.verify_at(&self.parent, &self.name)
    }

    fn verify_at(&self, parent: &Directory, name: &str) -> Result<()> {
        parent.check()?;
        match &self.payload {
            Payload::File(file, original) => {
                let now = parent.verify_entry(name, file)?;
                if (now.len(), now.mtime(), now.mtime_nsec())
                    != (original.len(), original.mtime(), original.mtime_nsec())
                {
                    return Err(parent.refuse("changed", name));
                }
            }
            Payload::Directory(directory, children) => {
                parent.verify_entry(name, &directory.0.file)?;
                let reached = parent.child(name)?;
                if !reached
                    .names()?
                    .iter()
                    .map(String::as_str)
                    .eq(children.iter().map(|child| child.name.as_str()))
                {
                    return Err(parent.refuse("changed", name));
                }
                for child in children {
                    child.verify_at(&reached, &child.name)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn same(&self, other: &Self) -> Result<bool> {
        self.verify()?;
        other.verify()?;
        let same = self.same_payload(other)?;
        self.verify()?;
        other.verify()?;
        Ok(same)
    }

    fn same_payload(&self, other: &Self) -> io::Result<bool> {
        match (&self.payload, &other.payload) {
            (Payload::File(left, a), Payload::File(right, b)) if a.len() == b.len() => {
                let mut left_buf = [0; 32 * 1024];
                let mut right_buf = [0; 32 * 1024];
                let mut offset = 0;
                while offset < a.len() {
                    let count = (a.len() - offset).min(left_buf.len() as u64) as usize;
                    left.read_exact_at(&mut left_buf[..count], offset)?;
                    right.read_exact_at(&mut right_buf[..count], offset)?;
                    if left_buf[..count] != right_buf[..count] {
                        return Ok(false);
                    }
                    offset += count as u64;
                }
                Ok(true)
            }
            (Payload::Directory(_, a), Payload::Directory(_, b)) if a.len() == b.len() => {
                for (left, right) in a.iter().zip(b) {
                    if left.name != right.name || !left.same_payload(right)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn sync_bytes(&self) -> Result<()> {
        match &self.payload {
            Payload::File(file, _) => file.sync_all()?,
            Payload::Directory(directory, children) => {
                for child in children {
                    child.sync_bytes()?;
                }
                directory.0.file.sync_all()?;
            }
        }
        Ok(())
    }

    pub(super) fn durable(&self) -> Result<()> {
        self.verify()?;
        self.sync_bytes()?;
        self.parent.durable()?;
        self.verify()
    }

    fn copy_into(&self, parent: &Directory, name: &str) -> Result<()> {
        match &self.payload {
            Payload::File(file, _) => {
                let mut input = file;
                input.rewind()?;
                let mut output = create_file(parent, name)?;
                io::copy(&mut input, &mut output)?;
                output.sync_all()?;
            }
            Payload::Directory(_, children) => {
                let directory = parent.ensure(name)?;
                for child in children {
                    child.copy_into(&directory, &child.name)?;
                }
                directory.0.file.sync_all()?;
            }
        }
        Ok(())
    }

    pub(super) fn publish(
        &self,
        root: &Directory,
        relative: &str,
        published: impl FnOnce(),
    ) -> Result<()> {
        let (directory, name) = split(relative);
        self.verify()?;
        let parent = root.ensure_path(directory)?;
        self.sync_bytes()?;
        self.verify()?;
        parent.check()?;
        match rename(&self.parent, &self.name, &parent, name) {
            Ok(()) => {
                published();
                self.verify_at(&parent, name)?;
                parent.durable()?;
                self.parent.0.file.sync_all()?;
                self.verify_at(&parent, name)
            }
            Err(Errno::XDEV) => self.publish_copy(&parent, name, published),
            Err(error) => Err(error.into()),
        }
    }

    fn publish_copy(&self, parent: &Directory, name: &str, published: impl FnOnce()) -> Result<()> {
        let (stage_name, stage) = parent.stage()?;
        let outcome = (|| {
            self.copy_into(&stage, "payload")?;
            let copy = stage
                .node("payload")?
                .ok_or_else(|| stage.refuse("verify", "payload"))?;
            if !self.same(&copy)? {
                return Err(stage.refuse("verify", "payload"));
            }
            parent.check()?;
            rename(&stage, "payload", parent, name)?;
            published();
            copy.verify_at(parent, name)?;
            parent.durable()?;
            self.retire_equal(&copy, parent, name)
        })();
        let cleanup = cleanup_stage(parent, &stage_name, &stage);
        outcome.and(cleanup)
    }

    pub(super) fn retire_existing(&self, destination: &Self) -> Result<()> {
        if self.aliases(destination)? {
            return Err(destination.parent.refuse("overlap", &destination.name));
        }
        if !self.same(destination)? {
            return Err(destination.parent.refuse("divergent", &destination.name));
        }
        destination.durable()?;
        self.retire_equal(destination, &destination.parent, &destination.name)
    }

    fn retire_equal(&self, destination: &Self, parent: &Directory, name: &str) -> Result<()> {
        self.verify()?;
        let (stage_name, stage) = self.parent.stage()?;
        if let Err(error) = rename(&self.parent, &self.name, &stage, "payload") {
            cleanup_stage(&self.parent, &stage_name, &stage)?;
            return Err(error.into());
        }
        let verified = (|| {
            self.verify_at(&stage, "payload")?;
            destination.verify_at(parent, name)?;
            if !self.same_payload(destination)? {
                return Err(parent.refuse("divergent", name));
            }
            self.verify_at(&stage, "payload")?;
            destination.verify_at(parent, name)
        })();
        if let Err(error) = verified {
            // Preserve a replacement without overwriting a new source name.
            self.parent.check()?;
            stage.check()?;
            rename(&stage, "payload", &self.parent, &self.name)?;
            cleanup_stage(&self.parent, &stage_name, &stage)?;
            return Err(error);
        }
        remove_verified(self, &stage, "payload")?;
        cleanup_stage(&self.parent, &stage_name, &stage)
    }
}

fn remove_verified(node: &Node, parent: &Directory, name: &str) -> Result<()> {
    node.verify_at(parent, name)?;
    let flags = if let Payload::Directory(_, children) = &node.payload {
        let directory = parent.child(name)?;
        for child in children {
            remove_verified(child, &directory, &child.name)?;
        }
        directory.check()?;
        directory.0.file.sync_all()?;
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    unlinkat(&parent.0.file, name, flags)?;
    parent.0.file.sync_all()?;
    Ok(())
}

fn cleanup_stage(parent: &Directory, name: &str, stage: &Directory) -> Result<()> {
    stage.check()?;
    if let Some(payload) = stage.node("payload")? {
        remove_verified(&payload, stage, "payload")?;
    }
    stage.check()?;
    unlinkat(&parent.0.file, name, AtFlags::REMOVEDIR)?;
    parent.0.file.sync_all()?;
    Ok(())
}

fn rename(from: &Directory, source: &str, to: &Directory, target: &str) -> rustix::io::Result<()> {
    renameat_with(
        &from.0.file,
        source,
        &to.0.file,
        target,
        RenameFlags::NOREPLACE,
    )
}

fn create_file(directory: &Directory, name: &str) -> Result<File> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(File::from(openat(
        &directory.0.file,
        name,
        flags,
        PRIVATE_FILE,
    )?))
}

pub(super) fn seed_file(root: &Directory, relative: &str, bytes: &[u8]) -> Result<()> {
    let (directory, name) = split(relative);
    let parent = root.ensure_path(directory)?;
    let (stage_name, stage) = parent.stage()?;
    let outcome = (|| {
        let mut file = create_file(&stage, "payload")?;
        file.write_all(bytes)?;
        file.sync_all()?;
        stage.check()?;
        rename(&stage, "payload", &parent, name)?;
        parent.verify_entry(name, &file)?;
        parent.durable()
    })();
    let cleanup = cleanup_stage(&parent, &stage_name, &stage);
    outcome.and(cleanup)
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_copy_verifies_and_retires_a_directory() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("notes")).unwrap();
        std::fs::write(source.path().join("notes/example.md"), b"retained").unwrap();
        let from = Directory::open(source.path()).unwrap();
        let to = Directory::open(target.path()).unwrap();
        let notes = from.node("notes").unwrap().unwrap();
        let mut published = false;
        // Invoke the exact EXDEV branch without requiring a second mount.
        notes
            .publish_copy(&to, "notes", || published = true)
            .unwrap();
        assert!(published);
        assert_eq!(
            std::fs::read(target.path().join("notes/example.md")).unwrap(),
            b"retained"
        );
        assert!(from.names().unwrap().is_empty());
        assert_eq!(to.names().unwrap(), ["notes"]);
    }

    #[test]
    fn alias_of_the_same_entry_cannot_be_retired() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("sample"), b"kept").unwrap();
        let root = Directory::open(data.path()).unwrap();
        let source = root.node("sample").unwrap().unwrap();
        let destination = root.node("sample").unwrap().unwrap();
        assert_eq!(
            source.retire_existing(&destination).unwrap_err().code(),
            "overlap"
        );
        assert_eq!(std::fs::read(data.path().join("sample")).unwrap(), b"kept");
    }
}
