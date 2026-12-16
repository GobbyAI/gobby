//! The dormant boundary for effects on a selected project checkout.
//!
//! The checkout directory's identity is pinned when it is opened, and the checkout itself
//! may not be a link. Each effect opens that directory again, checks the identity and
//! walks to the selected file from its handle without following links. A component
//! swapped after selection, even for an in-root link, refuses the effect before any byte
//! is read or written. A write stages the new content beside the file and renames it over
//! the selected name, so the destination is never partly written; [`LocalRoot::write`]
//! states its contract. Off unix every effect refuses until the Windows work lands
//! (ruling O3).

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use uuid::Uuid;

/// Python `skills/limits.py` `MAX_LOADED_FILE_BYTES`.
pub const MAX_LOADED_FILE_BYTES: usize = 1024 * 1024;
/// Python `_loader_files.py` samples this prefix before applying text size limits.
pub(crate) const BINARY_SAMPLE_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectTarget {
    Standalone,
    NodeLocal,
    UnavailableNode,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocalEffectError {
    ForeignProject,
    NodeUnavailable,
    UnsafePath,
    IdentityChanged,
    TooLarge,
    Cancelled,
    Io(io::ErrorKind),
}

impl std::fmt::Display for LocalEffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ForeignProject => f.write_str("Selected checkout belongs to another project"),
            Self::NodeUnavailable => f.write_str("Selected node is unavailable"),
            Self::UnsafePath => f.write_str("Path is outside the selected checkout"),
            Self::IdentityChanged => f.write_str("Selected file identity changed"),
            Self::TooLarge => write!(f, "File exceeds {MAX_LOADED_FILE_BYTES} byte limit"),
            Self::Cancelled => f.write_str("Local file effect was cancelled"),
            Self::Io(kind) => write!(f, "Local file effect failed: {kind}"),
        }
    }
}

impl std::error::Error for LocalEffectError {}

/// Write a document in the checkout admitted by the node transport.
///
/// The transport selected `checkout` for `project_id`; that selection is checked again
/// here through the pinned checkout handle, so a checkout replaced after admission is
/// refused as foreign. `cancelled` is read once, after every check and immediately
/// before the staged write begins: a cancellation seen there returns
/// [`LocalEffectError::Cancelled`] and writes nothing. A cancellation that arrives
/// after that point is not observed, and the atomic replace leaves either the old or
/// the new bytes.
pub fn write_node_document(
    project_id: Uuid,
    checkout: &Path,
    relative_path: &Path,
    document: &[u8],
    cancelled: impl Fn() -> bool,
) -> Result<(), LocalEffectError> {
    let root = LocalRoot::open(project_id, project_id, EffectTarget::NodeLocal, checkout)?;
    if checkout_project(&root)? != Some(project_id) {
        return Err(LocalEffectError::ForeignProject);
    }
    let file = root.select_file(relative_path)?;
    if cancelled() {
        return Err(LocalEffectError::Cancelled);
    }
    root.write(&file, document)
}

/// The project id recorded in the checkout's `.gobby/project.json`, read without
/// following links from the pinned checkout.
pub(crate) fn checkout_project(root: &LocalRoot) -> Result<Option<Uuid>, LocalEffectError> {
    #[derive(serde::Deserialize)]
    struct ProjectFile {
        id: Uuid,
    }
    let metadata = root.select_file(Path::new(".gobby/project.json"))?;
    let bytes = root.read(&metadata)?;
    Ok(serde_json::from_slice::<ProjectFile>(&bytes)
        .ok()
        .map(|project| project.id))
}

impl From<io::Error> for LocalEffectError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// (device, inode) of an opened entry.
type Identity = (u64, u64);

#[derive(Debug)]
pub struct LocalRoot {
    path: PathBuf,
    identity: Identity,
}

/// A file chosen below a [`LocalRoot`]. A write replaces the file, so the selection is
/// spent by it: select again before a later effect.
#[derive(Debug)]
pub struct SelectedFile {
    names: Vec<OsString>,
    identities: Vec<Identity>,
}

/// Why a walk from the root stopped.
enum Stop {
    /// The entry was a link, the wrong kind, or not the recorded identity.
    Refused,
    Io(io::Error),
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        if sys::is_entry_refusal(&error) {
            Self::Refused
        } else {
            Self::Io(error)
        }
    }
}

/// The selected file opened read-only, and the directory that holds it.
struct Reached {
    parent: File,
    file: File,
    identities: Vec<Identity>,
}

impl LocalRoot {
    /// List a directory beneath the pinned checkout without following links.
    #[cfg(unix)]
    pub(crate) fn list_directory(
        &self,
        relative: &Path,
    ) -> Result<Option<Vec<(OsString, rustix::fs::FileType)>>, LocalEffectError> {
        use std::os::unix::ffi::OsStrExt;

        let mut dir = sys::open_root(&self.path)?;
        if sys::identity(&dir)?.0 != self.identity {
            return Err(LocalEffectError::IdentityChanged);
        }
        let mut components = relative.components().peekable();
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                return Err(LocalEffectError::UnsafePath);
            };
            dir = match sys::open_at(&dir, name) {
                Ok(child) => child,
                Err(error)
                    if components.peek().is_none() && error.kind() == io::ErrorKind::NotFound =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            if !sys::identity(&dir)?.1 {
                return Err(LocalEffectError::UnsafePath);
            }
        }
        let mut entries = Vec::new();
        let directory = rustix::fs::Dir::read_from(&dir).map_err(io::Error::from)?;
        for entry in directory {
            let entry = entry.map_err(io::Error::from)?;
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                let name = std::ffi::OsStr::from_bytes(name);
                let kind = rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(io::Error::from)?;
                entries.push((
                    name.to_owned(),
                    rustix::fs::FileType::from_raw_mode(kind.st_mode),
                ));
            }
        }
        entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(Some(entries))
    }

    /// Admit a checkout for local effects. Scope and target are refused before any
    /// filesystem access, and an unavailable node never falls back to a hub-side path.
    pub fn open(
        caller_project: Uuid,
        checkout_project: Uuid,
        target: EffectTarget,
        checkout: &Path,
    ) -> Result<Self, LocalEffectError> {
        if caller_project != checkout_project {
            return Err(LocalEffectError::ForeignProject);
        }
        match target {
            EffectTarget::UnavailableNode => Err(LocalEffectError::NodeUnavailable),
            EffectTarget::Standalone | EffectTarget::NodeLocal => {
                let directory = sys::open_root(checkout).map_err(|error| {
                    if sys::is_entry_refusal(&error) {
                        LocalEffectError::UnsafePath
                    } else {
                        error.into()
                    }
                })?;
                let (identity, is_dir) = sys::identity(&directory)?;
                if !is_dir {
                    return Err(LocalEffectError::UnsafePath);
                }
                Ok(Self {
                    path: checkout.to_owned(),
                    identity,
                })
            }
        }
    }

    /// Select a regular file below the root. Every component must be a real directory
    /// entry: empty and absolute paths, `.`, `..` and links are refused.
    pub fn select_file(&self, relative: &Path) -> Result<SelectedFile, LocalEffectError> {
        let mut names = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => names.push(name.to_owned()),
                _ => return Err(LocalEffectError::UnsafePath),
            }
        }
        if names.is_empty() {
            return Err(LocalEffectError::UnsafePath);
        }
        match self.walk(&names, None) {
            Ok(reached) => Ok(SelectedFile {
                names,
                identities: reached.identities,
            }),
            Err(Stop::Refused) => Err(LocalEffectError::UnsafePath),
            Err(Stop::Io(error)) => Err(error.into()),
        }
    }

    /// Read at most [`MAX_LOADED_FILE_BYTES`] from the selected file.
    pub fn read(&self, file: &SelectedFile) -> Result<Vec<u8>, LocalEffectError> {
        let reached = self.reopen(file)?;
        let mut bytes = Vec::new();
        reached
            .file
            .take(MAX_LOADED_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_LOADED_FILE_BYTES {
            return Err(LocalEffectError::TooLarge);
        }
        Ok(bytes)
    }

    #[cfg(unix)]
    pub(crate) fn read_companion(
        &self,
        file: &SelectedFile,
    ) -> Result<Option<Vec<u8>>, LocalEffectError> {
        let mut file = self.reopen(file)?.file;
        let mut bytes = Vec::new();
        (&mut file)
            .take(BINARY_SAMPLE_BYTES as u64)
            .read_to_end(&mut bytes)?;
        if bytes.contains(&0) {
            return Ok(None);
        }
        file.take((MAX_LOADED_FILE_BYTES + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    /// Replace the selected file's content (ruling O2).
    ///
    /// The new content is staged through the held directory descriptor with exclusive
    /// create and no-follow, under a short random name, with the file's permissions, and
    /// synced. The selected name is checked to still be the selected file, the stage is
    /// renamed over it relative to the same descriptor, and the directory is synced.
    ///
    /// Tier 1 holds against any concurrent same-user change (rulings O2 and O2-a): effects
    /// reach only directories admitted by the no-follow identity walk from the pinned
    /// checkout root and the files selected in them, no link is followed, the destination
    /// is never partly written, and `Ok` comes only when a check after publication finds
    /// the staged file at the selected name.
    ///
    /// Tier 2 holds when no other writer changes the directory during the call: a file
    /// changed since selection refuses with `IdentityChanged` and nothing is displaced.
    ///
    /// Limitation: a same-user process that changes the directory during the call can have
    /// its entry replaced, as with Python's `os.replace`. A same-user process that moves an
    /// admitted directory during the call takes the write with it, onto the entry the
    /// caller selected. A failed write checks that the stage name still holds the staged
    /// file and then unlinks it; these are two operations, so a same-user process that
    /// swaps another entry in at the stage name between them can have that entry removed.
    /// Each such process already holds write access to the checkout (and, to move a
    /// directory out, to the destination), so no authority is crossed.
    pub fn write(&self, file: &SelectedFile, data: &[u8]) -> Result<(), LocalEffectError> {
        if data.len() > MAX_LOADED_FILE_BYTES {
            return Err(LocalEffectError::TooLarge);
        }
        let reached = self.reopen(file)?;
        let name = file.names.last().ok_or(LocalEffectError::UnsafePath)?;
        if sys::replace(&reached.parent, &reached.file, name, data)? {
            Ok(())
        } else {
            Err(LocalEffectError::IdentityChanged)
        }
    }

    /// Any failure to reach the recorded entries again means the selection no longer holds.
    fn reopen(&self, file: &SelectedFile) -> Result<Reached, LocalEffectError> {
        self.walk(&file.names, Some(&file.identities))
            .map_err(|_| LocalEffectError::IdentityChanged)
    }

    /// Walk `names` from a freshly opened root. With `expected`, every opened entry must
    /// carry the identity recorded at selection.
    fn walk(&self, names: &[OsString], expected: Option<&[Identity]>) -> Result<Reached, Stop> {
        let mut parent = sys::open_root(&self.path)?;
        if sys::identity(&parent)?.0 != self.identity {
            return Err(Stop::Refused);
        }
        let mut identities = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let last = index + 1 == names.len();
            let next = sys::open_at(&parent, name)?;
            let (identity, is_dir) = sys::identity(&next)?;
            let kind_ok = if last {
                sys::is_regular(&next)?
            } else {
                is_dir
            };
            if !kind_ok || expected.is_some_and(|recorded| recorded.get(index) != Some(&identity)) {
                return Err(Stop::Refused);
            }
            identities.push(identity);
            if last {
                return Ok(Reached {
                    parent,
                    file: next,
                    identities,
                });
            }
            parent = next;
        }
        Err(Stop::Refused)
    }
}

#[cfg(unix)]
mod sys {
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, Permissions};
    use std::io::{self, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::Identity;

    const STAGE_ATTEMPTS: usize = 16;

    /// Named points inside [`replace`] where a unit test acts on the directory.
    #[cfg(test)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Point {
        /// The staged bytes are synced and the target was checked; publication is next.
        BeforeRename,
    }

    #[cfg(test)]
    type Hook = Box<dyn FnMut(Point)>;

    #[cfg(test)]
    thread_local! {
        pub(super) static HOOK: std::cell::RefCell<Option<Hook>> =
            const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    fn reach(point: Point) {
        HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(point);
            }
        });
    }

    pub(super) fn open_root(path: &Path) -> io::Result<File> {
        // The checkout path comes from the project record. Links above the checkout, such
        // as /var on macOS, resolve once here. The checkout entry itself is opened by name
        // from its parent without following a link, so a trailing `/` or `/.` cannot
        // resolve a linked checkout, and the directory's identity is what is pinned.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Errno::NOTDIR.into());
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let parent = rustix::fs::open(parent, flags, Mode::empty())?;
        Ok(File::from(rustix::fs::openat(
            &parent,
            name,
            flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )?))
    }

    pub(super) fn open_at(directory: &File, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        Ok(File::from(rustix::fs::openat(
            directory,
            name,
            flags,
            Mode::empty(),
        )?))
    }

    pub(super) fn identity(file: &File) -> io::Result<(Identity, bool)> {
        let metadata = file.metadata()?;
        Ok(((metadata.dev(), metadata.ino()), metadata.is_dir()))
    }

    pub(super) fn is_regular(file: &File) -> io::Result<bool> {
        Ok(file.metadata()?.file_type().is_file())
    }

    /// A link refused by `O_NOFOLLOW` (ELOOP) and a file where a directory was expected
    /// (ENOTDIR) refuse the entry. They are not I/O faults.
    pub(super) fn is_entry_refusal(error: &io::Error) -> bool {
        error.raw_os_error().is_some_and(|code| {
            [Errno::LOOP, Errno::NOTDIR]
                .iter()
                .any(|refused| refused.raw_os_error() == code)
        })
    }

    /// Stage `data` in `directory` and rename it over `name`, all relative to the held
    /// directory descriptor. Returns false when `name` is not `current` before publication,
    /// or when the post-publication check does not find the staged file at `name`.
    pub(super) fn replace(
        directory: &File,
        current: &File,
        name: &OsStr,
        data: &[u8],
    ) -> io::Result<bool> {
        let (expected, _) = identity(current)?;
        let mode = current.metadata()?.mode() & 0o7777;
        let (stage, mut staged) = create_stage(directory)?;
        // Without the staged identity the stage cannot be told from a swapped-in entry, so
        // it is left in place rather than unlinked.
        let (owned, _) = identity(&staged)?;
        let prepared = staged
            .set_permissions(Permissions::from_mode(mode))
            .and_then(|()| staged.write_all(data))
            .and_then(|()| staged.sync_all())
            .and_then(|()| entry_is(directory, name, expected))
            .and_then(|unchanged| {
                if !unchanged {
                    return Ok(false);
                }
                #[cfg(test)]
                reach(Point::BeforeRename);
                rustix::fs::renameat(directory, &stage, directory, name)?;
                Ok(true)
            });
        match prepared {
            Ok(true) => {
                directory.sync_all()?;
                entry_is(directory, name, owned)
            }
            Ok(false) => {
                remove_owned_stage(directory, &stage, owned);
                Ok(false)
            }
            Err(error) => {
                remove_owned_stage(directory, &stage, owned);
                Err(error)
            }
        }
    }

    /// Whether `name` in `directory` is, without following a link, the regular file
    /// `identity`. Nothing is opened, so a FIFO at the name cannot block.
    fn entry_is(directory: &File, name: &OsStr, identity: Identity) -> io::Result<bool> {
        match rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(
                FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat_identity(&stat) == identity,
            ),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The same widening `std::os::unix::fs::MetadataExt::{dev, ino}` applies, so a stat
    /// identity equals [`identity`] of the same file. `dev_t` is `i32` on macOS and `u64`
    /// on Linux, so the cast is a no-op on some targets.
    #[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    fn stat_identity(stat: &rustix::fs::Stat) -> Identity {
        (stat.st_dev as u64, stat.st_ino as u64)
    }

    /// Unlink the stage name after checking that it still names the staged file, so an
    /// entry another process put there before the check is left alone. The check and the
    /// unlink are two operations; [`super::LocalRoot::write`] states the limitation.
    fn remove_owned_stage(directory: &File, stage: &OsStr, owned: Identity) {
        if matches!(entry_is(directory, stage, owned), Ok(true)) {
            let _ = rustix::fs::unlinkat(directory, stage, AtFlags::empty());
        }
    }

    /// Create the stage under a short random name that is not built from the target name.
    fn create_stage(directory: &File) -> io::Result<(OsString, File)> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for _ in 0..STAGE_ATTEMPTS {
            let stage = OsString::from(format!(".{}.stage", uuid::Uuid::new_v4().simple()));
            match rustix::fs::openat(directory, &stage, flags, Mode::RUSR | Mode::WUSR) {
                Ok(descriptor) => return Ok((stage, File::from(descriptor))),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::from(io::ErrorKind::AlreadyExists))
    }
}

#[cfg(not(unix))]
mod sys {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    use super::Identity;

    fn unsupported() -> io::Error {
        io::Error::from(io::ErrorKind::Unsupported)
    }

    pub(super) fn open_root(_path: &Path) -> io::Result<File> {
        Err(unsupported())
    }

    pub(super) fn open_at(_directory: &File, _name: &OsStr) -> io::Result<File> {
        Err(unsupported())
    }

    pub(super) fn identity(_file: &File) -> io::Result<(Identity, bool)> {
        Err(unsupported())
    }

    pub(super) fn is_regular(_file: &File) -> io::Result<bool> {
        Err(unsupported())
    }

    pub(super) fn is_entry_refusal(_error: &io::Error) -> bool {
        false
    }

    pub(super) fn replace(
        _directory: &File,
        _current: &File,
        _name: &OsStr,
        _data: &[u8],
    ) -> io::Result<bool> {
        Err(unsupported())
    }
}

#[cfg(all(test, unix))]
#[path = "local/tests.rs"]
mod tests;
