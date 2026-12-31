//! Descriptor-relative preflight and publication for maintenance migration.

use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, mkdirat, openat, readlinkat, renameat_with,
    statat, unlinkat,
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
        let mut directory = Self::filesystem_root()?;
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

    fn filesystem_root() -> Result<Self> {
        Ok(Self(Arc::new(HeldDirectory {
            file: File::from(openat(rustix::fs::CWD, "/", DIRECTORY, Mode::empty())?),
            path: PathBuf::from("/"),
            parent: None,
            boundary: false,
        })))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0.path
    }

    pub(super) fn file(&self) -> &File {
        &self.0.file
    }

    fn within(&self, ancestor: &Directory) -> Result<bool> {
        let ancestor = identity(&ancestor.0.file.metadata()?);
        let mut current = self;
        loop {
            if ancestor == identity(&current.0.file.metadata()?) {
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

    pub(super) fn projects(&self) -> Result<Option<Self>> {
        const PROJECTS: &str = "projects";
        self.check()?;
        if self.entry_type(PROJECTS)? != Some(FileType::Symlink) {
            return self.directory(PROJECTS);
        }
        if let Some(projects) = self.resolve_directory_link(PROJECTS)? {
            for name in projects.names()? {
                if let Some(project) = projects.probe_directory(&name)?
                    && let Some(attachments) = project.probe_directory("attachments")?
                    && attachments.has_pending_attachment()?
                {
                    return Err(self.linked_attachments_refusal(PROJECTS, projects.path()));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn project_attachments(&self, name: &str) -> Result<Option<Self>> {
        self.check()?;
        match self.entry_type(name)? {
            Some(FileType::Directory) => self.child(name)?.legacy_attachments(),
            Some(FileType::Symlink) => {
                if let Some(project) = self.resolve_directory_link(name)?
                    && let Some(attachments) = project.probe_directory("attachments")?
                    && attachments.has_entries()?
                {
                    return Err(self.linked_attachments_refusal(name, project.path()));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn legacy_attachments(&self) -> Result<Option<Self>> {
        const ATTACHMENTS: &str = "attachments";
        self.check()?;
        if self.entry_type(ATTACHMENTS)? != Some(FileType::Symlink) {
            return self.directory(ATTACHMENTS);
        }
        // A link target is only a preflight probe, never a source to publish.
        if let Some(target) = self.resolve_directory_link(ATTACHMENTS)?
            && target.has_entries()?
        {
            return Err(self.linked_attachments_refusal(ATTACHMENTS, target.path()));
        }
        Ok(None)
    }

    pub(super) fn entry_type(&self, name: &str) -> Result<Option<FileType>> {
        match statat(&self.0.file, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    // These probes classify links for preflight. No resolved linked directory
    // becomes a source or destination in the migration plan.
    fn probe_directory(&self, name: &str) -> Result<Option<Self>> {
        self.check()?;
        match self.entry_type(name)? {
            Some(FileType::Directory) => self.child(name).map(Some),
            Some(FileType::Symlink) => self.resolve_directory_link(name),
            _ => Ok(None),
        }
    }

    fn resolve_directory_link(&self, name: &str) -> Result<Option<Self>> {
        let target = match readlinkat(&self.0.file, name, Vec::new()) {
            Ok(target) => target,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let raw = std::ffi::OsStr::from_bytes(target.as_bytes());
        let target = match self.path().join(raw).canonicalize() {
            Ok(target) => target,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) || error.raw_os_error() == Some(Errno::LOOP.raw_os_error()) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if !target.symlink_metadata()?.is_dir() {
            return Ok(None);
        }
        if target == Path::new("/") {
            Self::filesystem_root().map(Some)
        } else {
            Self::open(&target).map(Some)
        }
    }

    fn linked_attachments_refusal(&self, name: &str, target: &Path) -> MigrationError {
        MigrationError::refusal(
            "linked_project_attachments",
            format_args!(
                "To migrate attachments at linked path {} (target {}), replace the link with the real directory or move the attachments under the Gobby home, then rerun.",
                self.path().join(name).display(),
                target.display(),
            ),
        )
    }

    fn has_pending_attachment(&self) -> Result<bool> {
        for name in self.names()? {
            let kind = self
                .entry_type(&name)?
                .ok_or_else(|| self.refuse("changed", &name))?;
            if kind != FileType::Directory || self.child(&name)?.has_pending_attachment()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn has_entries(&self) -> Result<bool> {
        self.check()?;
        let fd = openat(&self.0.file, ".", DIRECTORY, Mode::empty())?;
        for entry in Dir::new(fd)? {
            if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn check_tree_kinds(&self) -> Result<()> {
        for name in self.names()? {
            if let Some(child) = self.subdirectory(&name)? {
                child.check_tree_kinds()?;
            }
        }
        Ok(())
    }

    pub(super) fn restrict(&self) -> Result<()> {
        self.check()?;
        rustix::fs::fchmod(&self.0.file, PRIVATE_DIRECTORY)?;
        self.0.file.sync_all()?;
        Ok(())
    }

    pub(super) fn kind(&self, name: &str) -> Result<Option<FileType>> {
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
        let Some(snapshot) = self.snapshot(name)? else {
            return Ok(None);
        };
        Ok(Some(Node {
            name: name.to_owned(),
            path: self.path().join(name),
            parent: self.location()?,
            snapshot,
        }))
    }

    fn location(&self) -> Result<Location> {
        let mut current = self;
        let mut trail = Vec::new();
        while !current.0.boundary {
            let Some((parent, name)) = &current.0.parent else {
                break;
            };
            trail.push((name.clone(), identity(&current.0.file.metadata()?)));
            current = parent;
        }
        trail.reverse();
        Ok(Location {
            root: current.clone(),
            trail,
        })
    }

    fn snapshot(&self, name: &str) -> Result<Option<Snapshot>> {
        let snapshot = match self.kind(name)? {
            None => return Ok(None),
            Some(FileType::Directory) => {
                let directory = self.child(name)?;
                let metadata = directory.0.file.metadata()?;
                let children = directory
                    .names()?
                    .into_iter()
                    .map(|child| {
                        let snapshot = directory
                            .snapshot(&child)?
                            .ok_or_else(|| directory.refuse("changed", &child))?;
                        Ok((child, snapshot))
                    })
                    .collect::<Result<_>>()?;
                Snapshot {
                    metadata,
                    children: Some(children),
                }
            }
            Some(_) => Snapshot {
                metadata: self.read_file(name)?.1,
                children: None,
            },
        };
        Ok(Some(snapshot))
    }

    fn read_file(&self, name: &str) -> Result<(File, Metadata)> {
        self.check()?;
        if self.kind(name)? != Some(FileType::RegularFile) {
            return Err(self.refuse("changed", name));
        }
        let file = File::from(openat(&self.0.file, name, READ, Mode::empty())?);
        let metadata = self.verify_entry(name, &file)?;
        if !metadata.is_file() {
            return Err(self.refuse("changed", name));
        }
        Ok((file, metadata))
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
    path: PathBuf,
    parent: Location,
    snapshot: Snapshot,
}

type Identity = (u64, u64);

struct Location {
    root: Directory,
    trail: Vec<(String, Identity)>,
}

impl Location {
    fn open(&self) -> Result<Directory> {
        let mut current = self.root.clone();
        current.check()?;
        for (name, expected) in &self.trail {
            let child = current.child(name)?;
            if identity(&child.0.file.metadata()?) != *expected {
                return Err(current.refuse("changed", name));
            }
            current = child;
        }
        Ok(current)
    }
}

struct Snapshot {
    metadata: Metadata,
    children: Option<Vec<(String, Snapshot)>>,
}

fn identity(metadata: &Metadata) -> Identity {
    (metadata.dev(), metadata.ino())
}

impl Snapshot {
    fn check_metadata(&self, parent: &Directory, name: &str, current: &Metadata) -> Result<()> {
        let expected = &self.metadata;
        if identity(expected) != identity(current)
            || expected.is_dir() != current.is_dir()
            || (expected.is_file()
                && (expected.len(), expected.mtime(), expected.mtime_nsec())
                    != (current.len(), current.mtime(), current.mtime_nsec()))
        {
            return Err(parent.refuse("changed", name));
        }
        Ok(())
    }

    fn open_file(&self, parent: &Directory, name: &str) -> Result<File> {
        let (file, metadata) = parent.read_file(name)?;
        self.check_metadata(parent, name, &metadata)?;
        Ok(file)
    }

    fn open_directory(&self, parent: &Directory, name: &str) -> Result<Directory> {
        let child = parent.child(name)?;
        self.check_metadata(parent, name, &child.0.file.metadata()?)?;
        Ok(child)
    }

    fn check(&self, parent: &Directory, name: &str, sync: bool) -> Result<()> {
        if let Some(children) = &self.children {
            let directory = self.open_directory(parent, name)?;
            if !directory
                .names()?
                .iter()
                .map(String::as_str)
                .eq(children.iter().map(|(name, _)| name.as_str()))
            {
                return Err(parent.refuse("changed", name));
            }
            for (name, child) in children {
                child.check(&directory, name, sync)?;
            }
            if sync {
                directory.0.file.sync_all()?;
            }
        } else {
            let file = self.open_file(parent, name)?;
            if sync {
                file.sync_all()?;
            }
        }
        Ok(())
    }

    // Keep the top-level entry open across a rename. Descendant descriptors
    // are held only along the active traversal, not for the life of the plan.
    fn hold(&self, parent: &Directory, name: &str) -> Result<File> {
        if self.children.is_some() {
            Ok(self.open_directory(parent, name)?.0.file.try_clone()?)
        } else {
            self.open_file(parent, name)
        }
    }

    fn equal(
        &self,
        left: (&Directory, &str),
        other: &Self,
        right: (&Directory, &str),
    ) -> Result<bool> {
        match (&self.children, &other.children) {
            (None, None) if self.metadata.len() == other.metadata.len() => {
                let left = self.open_file(left.0, left.1)?;
                let right = other.open_file(right.0, right.1)?;
                let mut left_buf = [0; 32 * 1024];
                let mut right_buf = [0; 32 * 1024];
                let mut offset = 0;
                while offset < self.metadata.len() {
                    let count = (self.metadata.len() - offset).min(left_buf.len() as u64) as usize;
                    left.read_exact_at(&mut left_buf[..count], offset)?;
                    right.read_exact_at(&mut right_buf[..count], offset)?;
                    if left_buf[..count] != right_buf[..count] {
                        return Ok(false);
                    }
                    offset += count as u64;
                }
                Ok(true)
            }
            (Some(a), Some(b)) if a.len() == b.len() => {
                let left = self.open_directory(left.0, left.1)?;
                let right = other.open_directory(right.0, right.1)?;
                for ((left_name, a), (right_name, b)) in a.iter().zip(b) {
                    if left_name != right_name
                        || !a.equal((&left, left_name), b, (&right, right_name))?
                    {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn copy_into(&self, origin: (&Directory, &str), parent: &Directory, name: &str) -> Result<()> {
        if let Some(children) = &self.children {
            let source = self.open_directory(origin.0, origin.1)?;
            let directory = parent.ensure(name)?;
            for (name, child) in children {
                child.copy_into((&source, name), &directory, name)?;
            }
            directory.0.file.sync_all()?;
        } else {
            let mut input = self.open_file(origin.0, origin.1)?;
            let mut output = create_file(parent, name)?;
            io::copy(&mut input, &mut output)?;
            output.sync_all()?;
        }
        Ok(())
    }

    fn contains(&self, directory: Identity) -> bool {
        self.children.as_ref().is_some_and(|children| {
            identity(&self.metadata) == directory
                || children.iter().any(|(_, child)| child.contains(directory))
        })
    }
}

impl Node {
    pub(super) fn len(&self) -> Option<u64> {
        self.snapshot
            .metadata
            .is_file()
            .then_some(self.snapshot.metadata.len())
    }

    pub(super) fn overlaps(&self, root: &Directory) -> Result<bool> {
        if self.path.starts_with(root.path())
            || root.path().starts_with(&self.path)
            || self.parent.open()?.within(root)?
        {
            return Ok(true);
        }
        let mut current = Some(root);
        while let Some(ancestor) = current {
            if self
                .snapshot
                .contains(identity(&ancestor.0.file.metadata()?))
            {
                return Ok(true);
            }
            current = ancestor.0.parent.as_ref().map(|(parent, _)| parent);
        }
        Ok(false)
    }

    pub(super) fn aliases(&self, other: &Self) -> bool {
        identity(&self.snapshot.metadata) == identity(&other.snapshot.metadata)
    }

    pub(super) fn child_is_directory(&self, name: &str) -> bool {
        self.snapshot.children.as_ref().is_some_and(|children| {
            children
                .iter()
                .any(|(entry, child)| entry == name && child.children.is_some())
        })
    }

    pub(super) fn read(&self) -> Result<Vec<u8>> {
        let parent = self.parent.open()?;
        let mut file = self.snapshot.open_file(&parent, &self.name)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        self.verify()?;
        Ok(bytes)
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.snapshot.check(&self.parent.open()?, &self.name, false)
    }

    pub(super) fn same(&self, other: &Self) -> Result<bool> {
        let left = self.parent.open()?;
        let right = other.parent.open()?;
        self.snapshot.check(&left, &self.name, false)?;
        other.snapshot.check(&right, &other.name, false)?;
        let same =
            self.snapshot
                .equal((&left, &self.name), &other.snapshot, (&right, &other.name))?;
        self.snapshot.check(&left, &self.name, false)?;
        other.snapshot.check(&right, &other.name, false)?;
        Ok(same)
    }

    pub(super) fn durable(&self) -> Result<()> {
        let parent = self.parent.open()?;
        self.snapshot.check(&parent, &self.name, true)?;
        parent.durable()?;
        self.snapshot.check(&parent, &self.name, false)
    }

    pub(super) fn publish(
        &self,
        root: &Directory,
        relative: &str,
        published: impl FnOnce(),
    ) -> Result<()> {
        let (directory, name) = split(relative);
        let source = self.parent.open()?;
        self.snapshot.check(&source, &self.name, true)?;
        let held = self.snapshot.hold(&source, &self.name)?;
        let parent = root.ensure_path(directory)?;
        source.check()?;
        parent.check()?;
        match rename(&source, &self.name, &parent, name) {
            Ok(()) => {
                published();
                parent.verify_entry(name, &held)?;
                self.snapshot.check(&parent, name, false)?;
                parent.durable()?;
                source.0.file.sync_all()?;
                self.snapshot.check(&parent, name, false)
            }
            Err(Errno::XDEV) => {
                drop(held);
                drop(source);
                self.publish_copy(&parent, name, published)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn publish_copy(&self, parent: &Directory, name: &str, published: impl FnOnce()) -> Result<()> {
        let (stage_name, stage) = parent.stage()?;
        let outcome = (|| {
            let source = self.parent.open()?;
            self.snapshot
                .copy_into((&source, &self.name), &stage, "payload")?;
            drop(source);
            let copy = stage
                .node("payload")?
                .ok_or_else(|| stage.refuse("verify", "payload"))?;
            if !self.same(&copy)? {
                return Err(stage.refuse("verify", "payload"));
            }
            let held = copy.snapshot.hold(&stage, "payload")?;
            parent.check()?;
            rename(&stage, "payload", parent, name)?;
            published();
            parent.verify_entry(name, &held)?;
            parent.durable()?;
            self.retire_equal(&copy.snapshot, parent, name)
        })();
        let cleanup = cleanup_stage(parent, &stage_name, &stage);
        outcome.and(cleanup)
    }

    pub(super) fn retire_existing(&self, destination: &Self) -> Result<()> {
        if self.aliases(destination) {
            return Err(MigrationError::refusal(
                "overlap",
                destination.path.display(),
            ));
        }
        if !self.same(destination)? {
            return Err(MigrationError::refusal(
                "divergent",
                destination.path.display(),
            ));
        }
        destination.durable()?;
        let parent = destination.parent.open()?;
        self.retire_equal(&destination.snapshot, &parent, &destination.name)
    }

    fn retire_equal(&self, destination: &Snapshot, parent: &Directory, name: &str) -> Result<()> {
        let source = self.parent.open()?;
        let held = self.snapshot.hold(&source, &self.name)?;
        let (stage_name, stage) = source.stage()?;
        if let Err(error) = rename(&source, &self.name, &stage, "payload") {
            cleanup_stage(&source, &stage_name, &stage)?;
            return Err(error.into());
        }
        let verified = (|| {
            stage.verify_entry("payload", &held)?;
            self.snapshot.check(&stage, "payload", false)?;
            destination.check(parent, name, false)?;
            if !self
                .snapshot
                .equal((&stage, "payload"), destination, (parent, name))?
            {
                return Err(parent.refuse("divergent", name));
            }
            self.snapshot.check(&stage, "payload", false)?;
            destination.check(parent, name, false)
        })();
        if let Err(error) = verified {
            source.check()?;
            stage.check()?;
            rename(&stage, "payload", &source, &self.name)?;
            cleanup_stage(&source, &stage_name, &stage)?;
            return Err(error);
        }
        remove_verified(&self.snapshot, &stage, "payload")?;
        cleanup_stage(&source, &stage_name, &stage)
    }
}

fn remove_verified(node: &Snapshot, parent: &Directory, name: &str) -> Result<()> {
    node.check(parent, name, false)?;
    let flags = if let Some(children) = &node.children {
        let directory = node.open_directory(parent, name)?;
        for (name, child) in children {
            remove_verified(child, &directory, name)?;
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
        remove_verified(&payload.snapshot, stage, "payload")?;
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
