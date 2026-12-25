use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;

use gobby_core::files_home::{Admitted, FilesHomeError, Identity, ReadOnlyFilesHome, RelPath};

const GIT_POINTER_LIMIT: u64 = 8192;
const DIRECTORY_PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(128).unwrap();

#[derive(Clone)]
pub(crate) struct Root {
    path: PathBuf,
    home: Arc<ReadOnlyFilesHome>,
    identity: Identity,
}

impl Root {
    pub(crate) fn open(path: &Path) -> Result<Self, &'static str> {
        Self::admit(path).map_err(path_message)
    }

    fn admit(path: &Path) -> Result<Self, FilesHomeError> {
        if !is_root_path(path) {
            return Err(FilesHomeError::InvalidPath);
        }
        let home = ReadOnlyFilesHome::hold_readable(path)?;
        let identity = home.root_identity()?;
        Ok(Self {
            path: path.to_path_buf(),
            home: Arc::new(home),
            identity,
        })
    }

    fn is_current(&self) -> bool {
        self.home
            .root_identity()
            .is_ok_and(|identity| identity == self.identity)
    }

    fn hold_directory(
        &self,
        path: &Path,
        rel: &RelPath,
        expected: Identity,
    ) -> Result<Self, FilesHomeError> {
        let child = Self::admit(&self.path.join(path))?;
        if child.identity != expected || self.home.dir_identity(rel)? != expected {
            return Err(FilesHomeError::IdentityChanged);
        }
        Ok(child)
    }

    pub(crate) fn directory(
        &self,
        path: &Path,
        skip_file: bool,
    ) -> Result<Option<Self>, &'static str> {
        if path.as_os_str().is_empty() {
            return self
                .is_current()
                .then(|| Some(self.clone()))
                .ok_or(path_message(FilesHomeError::IdentityChanged));
        }
        let relative = path
            .components()
            .map(|component| match component {
                Component::Normal(name) => plain_name(name),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .ok_or("Invalid workflow path")?
            .join("/");
        let rel = RelPath::new(&relative).map_err(path_message)?;
        match self.home.dir_identity(&rel) {
            Ok(identity) => self
                .hold_directory(path, &rel, identity)
                .map(Some)
                .map_err(path_message),
            Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(FilesHomeError::Io(error))
                if error.kind() == ErrorKind::NotADirectory && skip_file =>
            {
                self.home
                    .open_read(&rel)
                    .map(|_| None)
                    .map_err(path_message)
            }
            Err(error) => Err(path_message(error)),
        }
    }

    pub(crate) fn same_directory(before: &Self, after: &Self) -> bool {
        before.identity == after.identity
    }

    pub(crate) fn entries(&self, directory: &Self) -> Result<Vec<OsString>, &'static str> {
        let mut scan = directory.home.scan_root().map_err(path_message)?;
        let mut names = Vec::new();
        loop {
            let mut page = directory
                .home
                .next_directory_page(&mut scan, DIRECTORY_PAGE_SIZE)
                .map_err(path_message)?;
            names.append(&mut page.names);
            if page.complete {
                names.sort_unstable();
                return Ok(names);
            }
        }
    }

    pub(crate) fn name(name: &OsStr) -> &OsStr {
        name
    }

    pub(crate) fn read_yaml(
        &self,
        directory: &Self,
        _path: &Path,
        name: &OsStr,
    ) -> Result<Option<String>, &'static str> {
        let name = plain_name(name).ok_or("Invalid workflow path")?;
        let rel = RelPath::new(name).map_err(path_message)?;
        let file = match directory.home.open_read(&rel) {
            Ok(file) => file,
            Err(FilesHomeError::NotRegular) if directory.home.dir_identity(&rel).is_ok() => {
                return Ok(None);
            }
            Err(error) => return Err(path_message(error)),
        };
        directory
            .read_text(&file)
            .map(Some)
            .map_err(|_| "Could not read workflow YAML")
    }

    fn read_text(&self, file: &Admitted<File>) -> Result<String, FilesHomeError> {
        let mut bytes = Vec::new();
        self.home.read_range(file, 0..file.len(), &mut bytes)?;
        String::from_utf8(bytes)
            .map_err(|error| FilesHomeError::Io(std::io::Error::new(ErrorKind::InvalidData, error)))
    }

    fn pointer(&self, name: &str) -> Result<Pointer, FilesHomeError> {
        let file = self.home.open_read(&RelPath::new(name)?)?;
        if file.len() > GIT_POINTER_LIMIT {
            return Err(FilesHomeError::LimitExceeded);
        }
        let text = self.read_text(&file)?;
        Ok(Pointer {
            identity: file.identity(),
            text,
        })
    }

    fn marker(&self) -> Result<Marker, FilesHomeError> {
        let rel = RelPath::new(".git")?;
        match self.home.dir_identity(&rel) {
            Ok(identity) => self
                .hold_directory(Path::new(".git"), &rel, identity)
                .map(Marker::Directory),
            Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                Ok(Marker::Absent)
            }
            Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotADirectory => {
                self.pointer(".git").map(Marker::Linked)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Pointer {
    identity: Identity,
    text: String,
}

enum Marker {
    Absent,
    Directory(Root),
    Linked(Pointer),
}

struct Probe {
    root: Root,
    marker: Marker,
}

impl Probe {
    fn is_current(&self) -> bool {
        match (&self.marker, self.root.marker()) {
            (Marker::Absent, Ok(Marker::Absent)) => true,
            (Marker::Directory(before), Ok(Marker::Directory(now))) => {
                before.identity == now.identity
            }
            (Marker::Linked(before), Ok(Marker::Linked(now))) => *before == now,
            _ => false,
        }
    }
}

struct Linked {
    metadata: Root,
    backlink: Pointer,
    backlink_parent: Root,
    marker_identity: Identity,
    relative_metadata: RelPath,
}

impl Linked {
    fn admit(linked: &Root, pointer: &Pointer) -> Option<(Root, Self)> {
        let metadata_path =
            pointer_path(linked, pointer.text.trim().strip_prefix("gitdir:")?.trim())?;
        let (main_path, relative_metadata) = primary_checkout(&metadata_path)?;
        let main = Root::admit(main_path).ok()?;
        let metadata = main
            .hold_directory(
                Path::new(relative_metadata.as_str()),
                &relative_metadata,
                main.home.dir_identity(&relative_metadata).ok()?,
            )
            .ok()?;
        let backlink = metadata.pointer("gitdir").ok()?;
        let backlink_path = pointer_path(&metadata, backlink.text.trim())?;
        if backlink_path.file_name()? != ".git" {
            return None;
        }
        let backlink_parent = Root::admit(backlink_path.parent()?).ok()?;
        if backlink_parent.identity != linked.identity
            || backlink_parent.pointer(".git").ok()?.identity != pointer.identity
        {
            return None;
        }
        Some((
            main,
            Self {
                metadata,
                backlink,
                backlink_parent,
                marker_identity: pointer.identity,
                relative_metadata,
            },
        ))
    }

    fn is_current(&self, main: &Root) -> bool {
        main.home
            .dir_identity(&self.relative_metadata)
            .is_ok_and(|identity| identity == self.metadata.identity)
            && self
                .metadata
                .pointer("gitdir")
                .is_ok_and(|backlink| backlink == self.backlink)
            && self
                .backlink_parent
                .pointer(".git")
                .is_ok_and(|marker| marker.identity == self.marker_identity)
    }
}

pub(crate) struct Selection {
    registered: Root,
    primary: Option<(Root, Linked)>,
    probes: Vec<Probe>,
}

impl Selection {
    pub(crate) fn admit(path: &Path) -> Option<Self> {
        let registered = Root::admit(path).ok()?;
        let mut selection = Self {
            registered,
            primary: None,
            probes: Vec::new(),
        };
        for ancestor in path
            .ancestors()
            .take_while(|path| path.file_name().is_some())
        {
            let root = if selection.probes.is_empty() {
                selection.registered.clone()
            } else {
                Root::admit(ancestor).ok()?
            };
            let marker = root.marker().ok()?;
            let decisive = !matches!(marker, Marker::Absent);
            if let Marker::Linked(pointer) = &marker {
                selection.primary = Some(Linked::admit(&root, pointer)?);
            }
            selection.probes.push(Probe { root, marker });
            if decisive {
                break;
            }
        }
        selection.is_current().then_some(selection)
    }

    pub(crate) fn root(&self) -> &Root {
        match &self.primary {
            Some((main, _)) => main,
            None => &self.registered,
        }
    }

    pub(crate) fn is_current(&self) -> bool {
        self.registered.is_current()
            && self.probes.iter().all(Probe::is_current)
            && self
                .primary
                .as_ref()
                .is_none_or(|(main, linked)| linked.is_current(main))
    }
}

fn primary_checkout(path: &Path) -> Option<(&Path, RelPath)> {
    let name = plain_name(path.file_name()?)?;
    let worktrees = path.parent()?;
    let git = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || git.file_name()? != ".git" {
        return None;
    }
    Some((
        git.parent()?,
        RelPath::new(&format!(".git/worktrees/{name}")).ok()?,
    ))
}

fn pointer_path(base: &Root, pointer: &str) -> Option<PathBuf> {
    let pointer = Path::new(pointer);
    if pointer.is_absolute() {
        return is_root_path(pointer).then(|| pointer.to_path_buf());
    }
    let mut path = base.path.clone();
    let mut named = false;
    for component in pointer.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if !named => {
                if !path.pop() {
                    return None;
                }
            }
            Component::Normal(name) => {
                path.push(plain_name(name)?);
                named = true;
            }
            _ => return None,
        }
    }
    (named && is_root_path(&path)).then_some(path)
}

fn plain_name(name: &OsStr) -> Option<&str> {
    let name = name.to_str()?;
    (!name.ends_with([' ', '.'])
        && !name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        && !name.chars().any(char::is_control))
    .then_some(name)
}

fn is_root_path(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)))
        && matches!(components.next(), Some(Component::RootDir))
        && path.file_name().is_some()
        && components.all(
            |component| matches!(component, Component::Normal(name) if plain_name(name).is_some()),
        )
}

fn path_message(error: FilesHomeError) -> &'static str {
    match error {
        FilesHomeError::IdentityChanged | FilesHomeError::Symlink => {
            "Workflow path escapes the trusted root or changed during resolution"
        }
        FilesHomeError::Io(error) if error.kind() == ErrorKind::NotFound => {
            "Workflow path unavailable"
        }
        _ => "Could not open workflow path",
    }
}
