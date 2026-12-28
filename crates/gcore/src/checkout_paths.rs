//! Resolves a path below a checkout as Python does, then opens it without following a link.
//!
//! The resolved path holds no link, so a link met while opening it was put there afterwards. The
//! path is refused then, and what was opened before stays the object that is read.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, fstat, openat, statat};
use rustix::io::{Errno, fcntl_dupfd_cloexec};

/// Why a path was not opened.
#[derive(Debug, PartialEq, Eq)]
pub enum PathError {
    /// It leads out of the checkout, or a link replaced a part of it after it was resolved.
    Outside,
    /// Nothing of the wanted kind holds it.
    Missing,
    /// It is a directory this process may not list.
    Denied,
    /// It could not be opened for another reason.
    Unopened(Errno),
}

/// A path below a checkout whose root is held open.
#[derive(Debug)]
pub struct Target {
    root: OwnedFd,
    /// The resolved path below the root. It is empty for the root itself.
    pub relative: PathBuf,
}

impl Target {
    /// Resolves `requested` against the checkout at `root`. An absolute path replaces the root, as
    /// `pathlib` joins them, so one inside the checkout is served.
    pub fn resolve(root: &Path, requested: &str) -> Result<Self, PathError> {
        let (base, _) = realpath(root);
        let (target, unresolved) = realpath(&base.join(requested));
        let relative = target
            .strip_prefix(&base)
            .map_err(|_| PathError::Outside)?
            .to_path_buf();
        if unresolved.iter().any(|link| target.starts_with(link)) {
            return Err(PathError::Missing);
        }
        let root = match openat(CWD, &base, directory_flags(), Mode::empty()) {
            Ok(root) => root,
            Err(Errno::ACCESS) if relative.as_os_str().is_empty() => return Err(PathError::Denied),
            Err(error) => return Err(unreached(error)),
        };
        Ok(Self { root, relative })
    }

    /// Resolve as usual and require the resulting root to be the directory already held by
    /// the caller. An admitted checkout replaced during path resolution cannot supply data.
    pub fn resolve_held(held: &OwnedFd, root: &Path, requested: &str) -> Result<Self, PathError> {
        let target = Self::resolve(root, requested)?;
        let expected = fstat(held).map_err(PathError::Unopened)?;
        let actual = fstat(&target.root).map_err(PathError::Unopened)?;
        if (expected.st_dev, expected.st_ino) != (actual.st_dev, actual.st_ino) {
            return Err(PathError::Outside);
        }
        Ok(target)
    }

    /// Open an exact canonical directory without following a symlink at any component.
    pub fn hold_root(root: &Path) -> Result<OwnedFd, PathError> {
        let relative = root.strip_prefix("/").map_err(|_| PathError::Outside)?;
        let base = openat(CWD, "/", directory_flags(), Mode::empty()).map_err(unreached)?;
        Self::below(&base, relative)?.directory()
    }

    /// Names `relative` below the directory `held` without resolving anything. Only plain names
    /// and `.` are accepted, so the path cannot climb out of `held` by its spelling, and every
    /// later open refuses a link on the way.
    pub fn below(held: &OwnedFd, relative: &Path) -> Result<Self, PathError> {
        let mut named = PathBuf::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => named.push(name),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(PathError::Outside);
                }
            }
        }
        let root = fcntl_dupfd_cloexec(held, 0).map_err(PathError::Unopened)?;
        Ok(Self {
            root,
            relative: named,
        })
    }

    /// Another handle on the held root.
    pub fn root(&self) -> Result<OwnedFd, PathError> {
        fcntl_dupfd_cloexec(&self.root, 0).map_err(PathError::Unopened)
    }

    /// Opens the directory the path names.
    pub fn directory(self) -> Result<OwnedFd, PathError> {
        enter(self.root, &self.relative)
    }

    /// Holds the existing parent and returns the leaf name without opening it.
    pub fn parent(self) -> Result<(OwnedFd, OsString), PathError> {
        let (Some(parent), Some(name)) = (self.relative.parent(), self.relative.file_name()) else {
            return Err(PathError::Missing);
        };
        Ok((enter(self.root, parent)?, name.to_owned()))
    }

    /// Whether the leaf is positively absent: its parent is held and a no-follow look at the leaf
    /// there reports `NOENT`. Any other outcome, an unreachable parent included, is not absence.
    pub fn is_absent(self) -> bool {
        self.parent().is_ok_and(|(parent, name)| {
            matches!(
                statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW),
                Err(Errno::NOENT)
            )
        })
    }

    /// Finds the regular file the path names.
    pub fn file(self) -> Result<FileEntry, PathError> {
        let (parent, name) = self.parent()?;
        let found = statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW);
        match found.as_ref().map(kind) {
            Ok(FileType::RegularFile) => {}
            Ok(FileType::Symlink) => return Err(PathError::Outside),
            _ => return Err(PathError::Missing),
        }
        Ok(FileEntry {
            size: found.map_or(0, |found| size(&found)),
            parent,
            name,
        })
    }

    /// Opens the regular file the path names, by the descriptor alone. A special file is refused as
    /// `Unopened(Errno::INVAL)` without waiting on it.
    pub fn open_file(self) -> Result<File, PathError> {
        let (parent, name) = self.parent()?;
        let entry = FileEntry {
            parent,
            name,
            size: 0,
        };
        entry.open().map_err(|error| match error {
            PathError::Unopened(Errno::NOENT | Errno::NOTDIR) => PathError::Missing,
            error => error,
        })
    }
}

/// A regular file in a directory that is held open.
#[derive(Debug)]
pub struct FileEntry {
    parent: OwnedFd,
    pub name: OsString,
    pub size: u64,
}

impl FileEntry {
    /// Opens the file for reading. The open does not wait for a pipe that took its name.
    pub fn open(&self) -> Result<File, PathError> {
        self.open_with(OFlags::RDONLY)
    }

    /// Open an existing regular file below the held checkout without truncating or following links.
    pub fn open_for_update(&self) -> Result<File, PathError> {
        self.open_with(OFlags::RDWR)
    }

    fn open_with(&self, access: OFlags) -> Result<File, PathError> {
        let flags = access | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let file = openat(&self.parent, &self.name, flags, Mode::empty()).map_err(|error| {
            if is_link(&self.parent, &self.name) {
                PathError::Outside
            } else {
                PathError::Unopened(error)
            }
        })?;
        match fstat(&file).as_ref().map(kind) {
            Ok(FileType::RegularFile) => Ok(File::from(file)),
            Ok(_) => Err(PathError::Unopened(Errno::INVAL)),
            Err(&error) => Err(PathError::Unopened(error)),
        }
    }
}

/// One name in a directory, with what it leads to when links are followed.
pub struct Child {
    pub name: OsString,
    stat: Result<Stat, Errno>,
    link: bool,
}

impl Child {
    /// Whether the name itself is a link, looked at in the held directory without following it.
    pub fn is_link(&self) -> bool {
        self.link
    }

    pub fn is_dir(&self) -> bool {
        self.stat
            .as_ref()
            .is_ok_and(|stat| kind(stat) == FileType::Directory)
    }

    pub fn size(&self) -> io::Result<u64> {
        self.stat.as_ref().map(size).map_err(|&error| error.into())
    }
}

/// The names in a held directory, in its own order. A link's target is looked at and never opened.
pub fn children(directory: &OwnedFd) -> io::Result<Vec<Child>> {
    let mut children = Vec::new();
    for entry in Dir::read_from(directory)? {
        let name = OsStr::from_bytes(entry?.file_name().to_bytes()).to_owned();
        if name == "." || name == ".." {
            continue;
        }
        let stat = statat(directory, &name, AtFlags::empty());
        let link = is_link(directory, &name);
        children.push(Child { name, stat, link });
    }
    Ok(children)
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW
}

/// Opens `relative` one component at a time.
fn enter(root: OwnedFd, relative: &Path) -> Result<OwnedFd, PathError> {
    let mut directory = root;
    let mut names = relative.iter().peekable();
    while let Some(name) = names.next() {
        directory = match openat(&directory, name, directory_flags(), Mode::empty()) {
            Ok(next) => next,
            Err(_) if is_link(&directory, name) => return Err(PathError::Outside),
            Err(Errno::ACCESS) if names.peek().is_none() && is_directory(&directory, name) => {
                return Err(PathError::Denied);
            }
            Err(error) => return Err(unreached(error)),
        };
    }
    Ok(directory)
}

/// A directory that could not be opened. A daemon that is short of descriptors or memory does not
/// report it as missing.
fn unreached(error: Errno) -> PathError {
    match error {
        Errno::NOENT | Errno::NOTDIR | Errno::ACCESS | Errno::PERM | Errno::NAMETOOLONG => {
            PathError::Missing
        }
        error => PathError::Unopened(error),
    }
}

fn is_link(directory: &OwnedFd, name: &OsStr) -> bool {
    holds(directory, name, FileType::Symlink)
}

fn is_directory(directory: &OwnedFd, name: &OsStr) -> bool {
    holds(directory, name, FileType::Directory)
}

fn holds(directory: &OwnedFd, name: &OsStr, wanted: FileType) -> bool {
    statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| kind(&stat) == wanted)
}

fn kind(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

fn size(stat: &Stat) -> u64 {
    u64::try_from(stat.st_size).unwrap_or(0)
}

/// One step of [`realpath`].
enum Step {
    Name(OsString),
    /// The target of this link is resolved.
    Resolved(PathBuf),
}

/// The absolute `path` as Python 3.14's `os.path.realpath` resolves it, with the links it left in
/// place because they form a loop or could not be read. A part that does not exist is kept, and no
/// number of links is too many.
fn realpath(path: &Path) -> (PathBuf, Vec<PathBuf>) {
    let mut unresolved = Vec::new();
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut rest = steps(path.as_os_str());
    let mut resolved = PathBuf::from("/");
    while let Some(step) = rest.pop() {
        let name = match step {
            Step::Resolved(link) => {
                seen.insert(link, Some(resolved.clone()));
                continue;
            }
            Step::Name(name) => name,
        };
        match Path::new(&name).components().next() {
            None | Some(Component::CurDir) => continue,
            Some(Component::ParentDir) => {
                resolved.pop();
                continue;
            }
            Some(_) => {}
        }
        let next = resolved.join(&name);
        if !fs::symlink_metadata(&next).is_ok_and(|found| found.is_symlink()) {
            resolved = next;
            continue;
        }
        match seen.get(&next) {
            Some(Some(target)) => {
                resolved = target.clone();
                continue;
            }
            Some(None) => {
                unresolved.push(next.clone());
                resolved = next;
                continue;
            }
            None => {}
        }
        let Ok(target) = fs::read_link(&next) else {
            unresolved.push(next.clone());
            resolved = next;
            continue;
        };
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        seen.insert(next.clone(), None);
        rest.push(Step::Resolved(next));
        rest.extend(steps(target.as_os_str()));
    }
    (resolved, unresolved)
}

/// The parts of `path`, the first one last.
fn steps(path: &OsStr) -> Vec<Step> {
    path.as_bytes()
        .split(|&byte| byte == b'/')
        .rev()
        .map(|name| Step::Name(OsString::from_vec(name.to_vec())))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    /// A checkout with `docs/guide.md`, beside a foreign directory that holds the same names.
    struct Fixture {
        _root: TempDir,
        local: PathBuf,
        foreign: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let base = root.path().canonicalize().unwrap();
            let (local, foreign) = (base.join("local"), base.join("foreign"));
            for (directory, content) in
                [(local.join("docs"), "local"), (foreign.clone(), "foreign")]
            {
                fs::create_dir_all(&directory).unwrap();
                fs::write(directory.join("guide.md"), content).unwrap();
            }
            fs::write(foreign.join("foreign.md"), "foreign").unwrap();
            Self {
                _root: root,
                local,
                foreign,
            }
        }

        fn target(&self, path: &str) -> Target {
            Target::resolve(&self.local, path).unwrap()
        }

        /// Puts a link to the foreign directory in the place of `docs`.
        fn swap(&self) {
            let docs = self.local.join("docs");
            fs::rename(&docs, self.local.join("retired")).unwrap();
            symlink(&self.foreign, docs).unwrap();
        }
    }

    fn names(directory: &OwnedFd) -> Vec<OsString> {
        children(directory)
            .unwrap()
            .into_iter()
            .map(|child| child.name)
            .collect()
    }

    fn content(entry: &FileEntry) -> String {
        let mut content = String::new();
        entry.open().unwrap().read_to_string(&mut content).unwrap();
        content
    }

    #[test]
    fn a_swapped_ancestor_is_not_listed() {
        let fixture = Fixture::new();
        let held = fixture.target("docs").directory().unwrap();
        let admitted = fixture.target("docs");
        fixture.swap();
        assert_eq!(names(&held), ["guide.md"]);
        assert_eq!(
            admitted.directory().map(|foreign| names(&foreign)),
            Err(PathError::Outside)
        );
    }

    #[test]
    fn a_swapped_ancestor_is_not_read() {
        let fixture = Fixture::new();
        let held = fixture.target("docs/guide.md").file().unwrap();
        let admitted = fixture.target("docs/guide.md");
        fixture.swap();
        assert_eq!(content(&held), "local");
        assert_eq!(
            admitted.file().map(|foreign| content(&foreign)),
            Err(PathError::Outside)
        );
    }

    #[test]
    fn a_swapped_file_is_not_opened() {
        let fixture = Fixture::new();
        let held = fixture.target("docs/guide.md").file().unwrap();
        let guide = fixture.local.join("docs/guide.md");
        fs::remove_file(&guide).unwrap();
        symlink(fixture.foreign.join("guide.md"), &guide).unwrap();
        assert_eq!(held.open().map(|_| ()), Err(PathError::Outside));
    }

    /// Every expected value is what Python 3.14.3's `os.path.realpath` gave for this tree.
    #[test]
    fn paths_resolve_as_python_resolves_them() {
        let fixture = Fixture::new();
        let local = &fixture.local;
        for (link, target) in [
            ("loop", "loop"),
            ("ping", "pong"),
            ("pong", "ping"),
            ("into", "docs"),
            ("twice", "into/../into"),
            ("gone", "absent/below"),
            ("round", "../local/docs"),
        ] {
            symlink(target, local.join(link)).unwrap();
        }
        symlink(local.join("docs"), local.join("absolute")).unwrap();
        for (path, expected, is_unresolved) in [
            ("", "", false),
            ("./docs//guide.md/", "docs/guide.md", false),
            ("loop", "loop", true),
            ("loop/x", "loop/x", true),
            ("loop/../docs", "docs", false),
            ("ping", "ping", true),
            ("ping/../pong", "ping", true),
            ("into/guide.md", "docs/guide.md", false),
            ("twice/guide.md", "docs/guide.md", false),
            ("gone", "absent/below", false),
            ("absent/../docs", "docs", false),
            ("docs/guide.md/../x", "docs/x", false),
            ("round/guide.md", "docs/guide.md", false),
            ("absolute/guide.md", "docs/guide.md", false),
            ("../local/docs", "docs", false),
        ] {
            let (resolved, unresolved) = realpath(&local.join(path));
            assert_eq!(resolved, local.join(expected), "{path}");
            assert_eq!(
                unresolved.iter().any(|link| resolved.starts_with(link)),
                is_unresolved,
                "{path}"
            );
        }
        assert_eq!(realpath(Path::new("/../..")).0, Path::new("/"));
    }

    /// More links than the system follows in one path, which Python resolves one by one.
    #[test]
    fn a_long_chain_of_links_is_followed() {
        let fixture = Fixture::new();
        symlink("docs", fixture.local.join("link0")).unwrap();
        for link in 1..100 {
            let target = format!("link{}", link - 1);
            symlink(target, fixture.local.join(format!("link{link}"))).unwrap();
        }
        let entry = fixture.target("link99/guide.md").file().unwrap();
        assert_eq!(content(&entry), "local");
    }

    #[test]
    fn a_path_reaches_only_its_kind() {
        let fixture = Fixture::new();
        symlink("loop", fixture.local.join("loop")).unwrap();
        let resolve = |path| Target::resolve(&fixture.local, path);
        for path in ["docs", "", "absent", "docs/guide.md/below"] {
            let found = resolve(path).and_then(Target::file);
            assert_eq!(found.map(|_| ()), Err(PathError::Missing), "{path}");
        }
        for path in ["docs/guide.md", "absent", "loop"] {
            let found = resolve(path).and_then(Target::directory);
            assert_eq!(found.map(|_| ()), Err(PathError::Missing), "{path}");
        }
        for path in ["..", "../foreign", "/"] {
            assert_eq!(resolve(path).map(|_| ()), Err(PathError::Outside), "{path}");
        }
        let absolute = fixture.local.join("docs/guide.md");
        assert!(resolve(absolute.to_str().unwrap()).unwrap().file().is_ok());
    }

    #[test]
    fn absence_is_reported_only_below_a_held_parent() {
        let fixture = Fixture::new();
        assert!(fixture.target("docs/absent.md").is_absent());
        assert!(!fixture.target("docs/guide.md").is_absent());
        assert!(!fixture.target("absent/below.md").is_absent());
    }

    #[test]
    fn a_listed_link_is_known_without_following_it() {
        let fixture = Fixture::new();
        let docs = fixture.local.join("docs");
        symlink("guide.md", docs.join("inside.md")).unwrap();
        symlink("absent.md", docs.join("dangling.md")).unwrap();
        let listed = children(&fixture.target("docs").directory().unwrap()).unwrap();
        let mut links: Vec<_> = listed
            .iter()
            .map(|child| (child.name.to_str().unwrap().to_owned(), child.is_link()))
            .collect();
        links.sort_unstable();
        assert_eq!(
            links,
            [
                ("dangling.md".to_owned(), true),
                ("guide.md".to_owned(), false),
                ("inside.md".to_owned(), true),
            ]
        );
    }
}
