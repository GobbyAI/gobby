//! Verifies a checkout's metadata through held descriptors and copies what Git needs into a
//! private snapshot directory with a config the daemon writes.

use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, File, FileTimes};
use std::io::{self, ErrorKind, Read as _};
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use super::{Checkout, CheckoutIdentity, RemovalConfig};
use crate::files_home::Identity;
use crate::files_home::sys::{
    DIRECTORY_FLAGS, c_name, fstat, identity, kind, list_directory, open_at, stat_at,
};

mod registered_config;

const FILE_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
/// `HEAD`, a loose ref, `gitdir` or `commondir`.
pub(super) const LINE_CAP: u64 = 4 * 1024;
const CONFIG_CAP: u64 = 1024 * 1024;
const LIST_CAP: u64 = 64 * 1024 * 1024;
pub(super) const INDEX_CAP: u64 = 256 * 1024 * 1024;
pub(super) const REF_COUNT_CAP: usize = 100_000;
const REF_DEPTH_CAP: usize = 32;
const GITLINK: u32 = 0o160000;

/// Held Git metadata for a checkout whose root the caller has already authorized.
#[derive(Debug)]
pub struct HeldCheckoutGit {
    root: File,
    identity: CheckoutIdentity,
    metadata: Metadata,
}

impl HeldCheckoutGit {
    /// Match the authorized root descriptor to its path and hold its own and common metadata.
    /// The caller establishes that the checkout and any linked repository are in its scope.
    pub fn open(root_path: &Path, root: File) -> io::Result<Self> {
        if !crate::held_directory::still_names(root_path, &root) {
            return Err(refused());
        }
        let (marker, metadata) = metadata_for(root_path, &root, GitFilePolicy::Registered)?;
        let identity = metadata.observation(root_path, &root, &marker)?;
        if kind(&marker) == libc::S_IFDIR && identity.marker != identity.own {
            return Err(refused());
        }
        let held = Self {
            root,
            identity,
            metadata,
        };
        held.confirm()?;
        Ok(held)
    }

    pub(super) fn identity(&self) -> &CheckoutIdentity {
        &self.identity
    }

    pub(super) fn open_object_directory(&self) -> io::Result<File> {
        self.confirm()?;
        open_at(
            self.metadata.common.as_raw_fd(),
            c"objects",
            DIRECTORY_FLAGS,
            0,
        )
        .map(File::from)
    }

    pub(super) fn open_common_directory(&self) -> io::Result<(&Path, File)> {
        self.confirm()?;
        Ok((
            &self.metadata.common_path,
            File::from(self.metadata.common.try_clone()?),
        ))
    }

    pub(super) fn open_own_directory(&self) -> io::Result<(&Path, File)> {
        self.confirm()?;
        Ok((
            self.metadata
                .linked
                .as_deref()
                .unwrap_or(&self.metadata.common_path),
            File::from(self.metadata.own.try_clone()?),
        ))
    }

    pub(super) fn visit_packed_refs(
        &self,
        oid_len: usize,
        visitor: impl FnMut(&[u8], &[u8]),
    ) -> io::Result<()> {
        self.confirm()?;
        if let Some(bytes) = optional(&self.metadata.common, c"packed-refs", LIST_CAP)? {
            check_packed_refs(&bytes, oid_len, visitor)?;
        }
        self.confirm()
    }

    /// Open the checkout's own index for a bounded read by the caller. An absent index is normal.
    pub fn open_index(&self) -> io::Result<Option<File>> {
        self.confirm()?;
        let file = match open_regular(&self.metadata.own, c"index") {
            Ok((file, _)) => Some(file),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        self.confirm()?;
        Ok(file)
    }

    /// Copy the held index into a fresh path in the caller's private directory.
    /// Return `false` for an absent index without creating a destination.
    pub fn copy_index(&self, destination: &Path) -> io::Result<bool> {
        let Some(source) = self.open_index()? else {
            return Ok(false);
        };
        let metadata = source.metadata()?;
        if metadata.len() > INDEX_CAP {
            return Err(refused());
        }
        let modified = metadata.modified()?;
        let directory = destination.parent().ok_or_else(refused)?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        let copied = io::copy(&mut (&source).take(INDEX_CAP + 1), temporary.as_file_mut())?;
        if copied > INDEX_CAP
            || copied != metadata.len()
            || source.metadata()?.modified()? != modified
        {
            return Err(refused());
        }
        temporary
            .as_file()
            .set_times(FileTimes::new().set_modified(modified))?;
        temporary
            .persist_noclobber(destination)
            .map_err(io::Error::from)?;
        Ok(true)
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        let root_path = self.identity.root_path();
        let marker = stat_at(self.root.as_raw_fd(), c".git")?;
        if !crate::held_directory::still_names(root_path, &self.root)
            || identity(&marker) != self.identity.marker
        {
            return Err(refused());
        }
        self.metadata.recheck(&self.root, &marker)?;
        let common_path = &self.metadata.common_path;
        let own_path = self.metadata.linked.as_ref().unwrap_or(common_path);
        match (
            &self.metadata.linked,
            optional(&self.metadata.own, c"commondir", LINE_CAP)?,
        ) {
            (Some(git_dir), Some(pointer))
                if git_dir.join(path_from(line(&pointer)?)) == *common_path => {}
            (None, None) => {}
            _ => return Err(refused()),
        }
        if path_identity(own_path)? != self.identity.own
            || path_identity(common_path)? != self.identity.common
            || marker_identity(&self.root)? != self.identity.marker
            || !crate::held_directory::still_names(root_path, &self.root)
        {
            return Err(refused());
        }
        if let Some(expected) = &self.metadata.gitfile {
            let root_fd: OwnedFd = self.root.try_clone()?.into();
            let (pointer, status) = read_file(&root_fd, c".git", LINE_CAP)?;
            if &pointer != expected || identity(&status) != self.identity.marker {
                return Err(refused());
            }
        }
        Ok(())
    }
}

fn refused() -> io::Error {
    io::Error::from(ErrorKind::InvalidData)
}

pub(super) fn removal_config(expected: &CheckoutIdentity) -> io::Result<RemovalConfig> {
    let path = expected.root_path();
    let root = crate::held_directory::open(path)?;
    let (marker, metadata) = checkout_metadata(path, &root)?;
    if &metadata.observation(path, &root, &marker)? != expected || has_grafts(&metadata.common)? {
        return Err(refused());
    }
    let common = read_capped(&metadata.common, c"config", CONFIG_CAP)?;
    let worktree = optional(&metadata.own, c"config.worktree", CONFIG_CAP)?;
    reject_executable_config(&common)?;
    Carried::parse(&common)?;
    if let Some(config) = &worktree {
        reject_executable_config(config)?;
        Carried::parse(config)?;
    }
    metadata.recheck(&root, &marker)?;
    if !crate::held_directory::still_names(path, &root) {
        return Err(refused());
    }
    Ok(RemovalConfig {
        common: Sha256::digest(common).into(),
        worktree: worktree.map(|bytes| Sha256::digest(bytes).into()),
    })
}

/// Verifies the checkout at `root_path` and writes its snapshot.
pub(super) fn take(
    root_path: PathBuf,
    verified: Option<CheckoutIdentity>,
    strict_history: bool,
) -> io::Result<Checkout> {
    let root = crate::held_directory::open(&root_path)?;
    let (marker, metadata) = checkout_metadata(&root_path, &root)?;
    if strict_history && has_grafts(&metadata.common)? {
        return Err(refused());
    }
    if let Some(expected) = &verified
        && &metadata.observation(&root_path, &root, &marker)? != expected
    {
        return Err(refused());
    }
    let objects_dir = open_at(metadata.common.as_raw_fd(), c"objects", DIRECTORY_FLAGS, 0)?;
    if holds_alternates(&objects_dir)? {
        return Err(refused());
    }
    let objects = metadata.common_path.join("objects");
    let objects_identity = identity(&fstat(objects_dir.as_fd())?);
    if path_identity(&objects)? != objects_identity {
        return Err(refused());
    }

    let snapshot = tempfile::Builder::new().prefix("gobby-git-").tempdir()?;
    let directory = snapshot.path();
    let config = write_snapshot_config(&metadata, &directory.join("config"), strict_history)?;
    let hex = config.hex_len();
    let head = read_capped(&metadata.own, c"HEAD", LINE_CAP)?;
    let current_branch = current_branch(&head, hex)?;
    fs::write(directory.join("HEAD"), &head)?;
    let refs = open_at(metadata.common.as_raw_fd(), c"refs", DIRECTORY_FLAGS, 0)?;
    mirror_refs(&refs, &directory.join("refs"), hex, 0, &mut 0)?;
    if let Some(packed) = optional(&metadata.common, c"packed-refs", LIST_CAP)? {
        check_packed_refs(&packed, hex, |_, _| {})?;
        fs::write(directory.join("packed-refs"), packed)?;
    }
    if let Some(shallow) = optional(&metadata.common, c"shallow", LIST_CAP)? {
        check_lines(&shallow, |line| is_hex(line, hex))?;
        fs::write(directory.join("shallow"), shallow)?;
    }
    copy_common_exclude(&metadata.common, directory)?;
    let holds_gitlink = copy_index(&metadata.own, &directory.join("index"), hex / 2)?;
    link_objects(&objects, &directory.join("objects"))?;

    // The copies came from the metadata verified above only if it is still in place.
    if marker_identity(&root)? != identity(&marker)
        || metadata.recheck(&root, &marker).is_err()
        || verified
            .as_ref()
            .is_some_and(|expected| observe(&root_path, &root).ok().as_ref() != Some(expected))
    {
        return Err(refused());
    }
    Ok(Checkout {
        root_path,
        root,
        marker: identity(&marker),
        objects,
        objects_identity,
        verified,
        snapshot,
        current_branch,
        holds_gitlink,
        oid_hex_len: hex,
    })
}

fn checkout_metadata(root_path: &Path, root: &File) -> io::Result<(libc::stat, Metadata)> {
    metadata_for(root_path, root, GitFilePolicy::LinkedOnly)
}

#[derive(Clone, Copy)]
enum GitFilePolicy {
    LinkedOnly,
    Registered,
}

fn metadata_for(
    root_path: &Path,
    root: &File,
    policy: GitFilePolicy,
) -> io::Result<(libc::stat, Metadata)> {
    let marker = stat_at(root.as_raw_fd(), c".git")?;
    let metadata = match kind(&marker) {
        libc::S_IFDIR => main_metadata(root, root_path)?,
        libc::S_IFREG => gitfile_metadata(root_path, root, &marker, policy)?,
        _ => return Err(refused()),
    };
    Ok((marker, metadata))
}

pub(super) fn observe(root_path: &Path, root: &File) -> io::Result<CheckoutIdentity> {
    let (marker, metadata) = checkout_metadata(root_path, root)?;
    let observation = metadata.observation(root_path, root, &marker)?;
    if !crate::held_directory::still_names(root_path, root)
        || marker_identity(root)? != observation.marker
    {
        return Err(refused());
    }
    metadata.recheck(root, &marker)?;
    Ok(observation)
}

/// The identity of the held root's `.git` entry itself.
pub(super) fn marker_identity(root: &File) -> io::Result<Identity> {
    Ok(identity(&stat_at(root.as_raw_fd(), c".git")?))
}

/// The identity of what `path` names, without following a final symlink.
pub(super) fn path_identity(path: &Path) -> io::Result<Identity> {
    Ok(identity(&stat_at(
        libc::AT_FDCWD,
        &c_name(path.as_os_str().as_bytes())?,
    )?))
}

/// A checkout's own metadata directory (`HEAD`, the index) and its common directory (config,
/// refs, objects). They are one directory for a main checkout.
#[derive(Debug)]
struct Metadata {
    own: OwnedFd,
    common: OwnedFd,
    common_path: PathBuf,
    linked: Option<PathBuf>,
    gitfile: Option<Vec<u8>>,
}

impl Metadata {
    fn observation(
        &self,
        root_path: &Path,
        root: &File,
        marker: &libc::stat,
    ) -> io::Result<CheckoutIdentity> {
        Ok(CheckoutIdentity {
            root_path: root_path.to_owned(),
            root: identity(&fstat(root.as_fd())?),
            marker: identity(marker),
            own: identity(&fstat(self.own.as_fd())?),
            common: identity(&fstat(self.common.as_fd())?),
            linked: self.linked.is_some(),
        })
    }

    /// A linked worktree's registration still holds; a main checkout needs nothing more.
    fn recheck(&self, root: &File, marker: &libc::stat) -> io::Result<()> {
        if let Some(git_dir) = &self.linked {
            check_linked(
                root,
                marker,
                git_dir,
                &self.own,
                &self.common,
                self.gitfile.is_some(),
            )?;
        }
        Ok(())
    }
}

fn main_metadata(root: &File, root_path: &Path) -> io::Result<Metadata> {
    let own = open_at(root.as_raw_fd(), c".git", DIRECTORY_FLAGS, 0)?;
    if stat_entry(&own, c"commondir")?.is_some() {
        return Err(refused());
    }
    let common_path = root_path.join(".git");
    if path_identity(&common_path)? != identity(&fstat(own.as_fd())?) {
        return Err(refused());
    }
    Ok(Metadata {
        common: own.try_clone()?,
        own,
        common_path,
        linked: None,
        gitfile: None,
    })
}

fn gitfile_metadata(
    root_path: &Path,
    root: &File,
    marker: &libc::stat,
    policy: GitFilePolicy,
) -> io::Result<Metadata> {
    let root_fd: OwnedFd = root.try_clone()?.into();
    let (pointer, opened_marker) = read_file(&root_fd, c".git", LINE_CAP)?;
    if identity(&opened_marker) != identity(marker) {
        return Err(refused());
    }
    let git_dir = path_from(
        line(&pointer)?
            .strip_prefix(b"gitdir: ")
            .ok_or_else(refused)?,
    );
    if !git_dir.is_absolute() && matches!(policy, GitFilePolicy::LinkedOnly) {
        return Err(refused());
    }
    let git_dir = root_path.join(git_dir);
    let own = open_path(&git_dir)?;
    let Some(common_pointer) = optional(&own, c"commondir", LINE_CAP)? else {
        if matches!(policy, GitFilePolicy::LinkedOnly) {
            return Err(refused());
        }
        return Ok(Metadata {
            common: own.try_clone()?,
            own,
            common_path: git_dir,
            linked: None,
            gitfile: Some(pointer),
        });
    };
    let common_path = git_dir.join(path_from(line(&common_pointer)?));
    let common = open_path(&common_path)?;
    let registered = matches!(policy, GitFilePolicy::Registered);
    check_linked(root, marker, &git_dir, &own, &common, registered)?;
    Ok(Metadata {
        own,
        common,
        common_path,
        linked: Some(git_dir),
        gitfile: registered.then_some(pointer),
    })
}

/// The metadata's `gitdir` file names this root's `.git` marker, and the common directory
/// registers the metadata directory under `worktrees/`.
fn check_linked(
    root: &File,
    marker: &libc::stat,
    git_dir: &Path,
    own: &OwnedFd,
    common: &OwnedFd,
    registered: bool,
) -> io::Result<()> {
    let backlink = path_from(line(&read_capped(own, c"gitdir", LINE_CAP)?)?);
    let backlink = if registered {
        git_dir.join(backlink)
    } else {
        backlink
    };
    let parent = fs::metadata(backlink.parent().ok_or_else(refused)?)?;
    let root_metadata = root.metadata()?;
    if backlink.file_name() != Some(OsStr::new(".git"))
        || (parent.dev(), parent.ino()) != (root_metadata.dev(), root_metadata.ino())
        || path_identity(&backlink)? != identity(marker)
    {
        return Err(refused());
    }
    let name = git_dir.file_name().ok_or_else(refused)?;
    let worktrees = open_at(common.as_raw_fd(), c"worktrees", DIRECTORY_FLAGS, 0)?;
    let registered = stat_at(worktrees.as_raw_fd(), &c_name(name.as_bytes())?)?;
    if identity(&registered) != identity(&fstat(own.as_fd())?) {
        return Err(refused());
    }
    Ok(())
}

fn open_path(path: &Path) -> io::Result<OwnedFd> {
    open_at(
        libc::AT_FDCWD,
        &c_name(path.as_os_str().as_bytes())?,
        DIRECTORY_FLAGS,
        0,
    )
}

fn path_from(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

/// `name` in `directory` without following it, or `None` when it is absent.
fn stat_entry(directory: &OwnedFd, name: &CStr) -> io::Result<Option<libc::stat>> {
    match stat_at(directory.as_raw_fd(), name) {
        Ok(status) => Ok(Some(status)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the object directory lists alternates, which would send object reads elsewhere.
fn has_grafts(common: &OwnedFd) -> io::Result<bool> {
    match open_at(common.as_raw_fd(), c"info", DIRECTORY_FLAGS, 0) {
        Ok(info) => Ok(stat_entry(&info, c"grafts")?.is_some()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn copy_common_exclude(common: &OwnedFd, snapshot: &Path) -> io::Result<()> {
    let info = match open_at(common.as_raw_fd(), c"info", DIRECTORY_FLAGS, 0) {
        Ok(info) => info,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Some(exclude) = optional(&info, c"exclude", LIST_CAP)? {
        let destination = snapshot.join("info");
        fs::create_dir(&destination)?;
        fs::write(destination.join("exclude"), exclude)?;
    }
    Ok(())
}

fn reject_executable_config(bytes: &[u8]) -> io::Result<()> {
    let config = std::str::from_utf8(bytes).map_err(|_| refused())?;
    for line in config.lines() {
        if let Some(section) = line.trim().strip_prefix('[') {
            let name = section
                .trim_start()
                .split([' ', '\t', '.', ']'])
                .next()
                .unwrap_or_default();
            if ["filter", "include", "includeIf"]
                .iter()
                .any(|protected| name.eq_ignore_ascii_case(protected))
            {
                return Err(refused());
            }
        }
    }
    Ok(())
}

fn holds_alternates(objects: &OwnedFd) -> io::Result<bool> {
    let Some(info) = stat_entry(objects, c"info")? else {
        return Ok(false);
    };
    if kind(&info) != libc::S_IFDIR {
        return Err(refused());
    }
    let info = open_at(objects.as_raw_fd(), c"info", DIRECTORY_FLAGS, 0)?;
    Ok(stat_entry(&info, c"alternates")?.is_some())
}

/// Git's object view: a private directory whose `pack` and two-digit fan-out entries link to
/// the verified object directory's, and which has no `info` directory, so Git has no
/// alternates file to read whatever the live directory later holds.
fn link_objects(objects: &Path, view: &Path) -> io::Result<()> {
    fs::create_dir(view)?;
    std::os::unix::fs::symlink(objects.join("pack"), view.join("pack"))?;
    for byte in 0..=u8::MAX {
        let name = format!("{byte:02x}");
        std::os::unix::fs::symlink(objects.join(&name), view.join(&name))?;
    }
    Ok(())
}

/// A regular file's bytes, refused past `cap`.
fn read_capped(directory: &OwnedFd, name: &CStr, cap: u64) -> io::Result<Vec<u8>> {
    let (bytes, _) = read_file(directory, name, cap)?;
    Ok(bytes)
}

fn read_file(directory: &OwnedFd, name: &CStr, cap: u64) -> io::Result<(Vec<u8>, libc::stat)> {
    let (file, status) = open_regular(directory, name)?;
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(refused());
    }
    Ok((bytes, status))
}

fn open_regular(directory: &OwnedFd, name: &CStr) -> io::Result<(File, libc::stat)> {
    let fd = open_at(directory.as_raw_fd(), name, FILE_FLAGS, 0)?;
    let status = fstat(fd.as_fd())?;
    if kind(&status) != libc::S_IFREG {
        return Err(refused());
    }
    Ok((File::from(fd), status))
}

fn optional(directory: &OwnedFd, name: &CStr, cap: u64) -> io::Result<Option<Vec<u8>>> {
    match read_capped(directory, name, cap) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The single line of a one-line metadata file, without its newline.
pub(super) fn line(bytes: &[u8]) -> io::Result<&[u8]> {
    let text = bytes.strip_suffix(b"\n").ok_or_else(refused)?;
    if text.is_empty() || text.iter().any(|&byte| byte < b' ' || byte == 0x7f) {
        return Err(refused());
    }
    Ok(text)
}

pub(super) fn is_hex(text: &[u8], len: usize) -> bool {
    text.len() == len
        && text
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A ref name as Git stores it: under `refs/`, printable, without spaces.
fn is_ref_name(text: &[u8]) -> bool {
    text.starts_with(b"refs/") && text.iter().all(|&byte| byte > b' ' && byte != 0x7f)
}

fn check_lines(bytes: &[u8], valid: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if body.is_empty() || body.split(|&byte| byte == b'\n').all(valid) {
        Ok(())
    } else {
        Err(refused())
    }
}

/// `HEAD` names a ref or holds an object ID. The branch is what `git branch --show-current`
/// prints: the name under `refs/heads/`, or nothing.
fn current_branch(head: &[u8], hex: usize) -> io::Result<String> {
    let text = line(head)?;
    if let Some(target) = text.strip_prefix(b"ref: ") {
        if !is_ref_name(target) {
            return Err(refused());
        }
        let branch = target.strip_prefix(b"refs/heads/").unwrap_or_default();
        return String::from_utf8(branch.to_vec()).map_err(|_| refused());
    }
    if is_hex(text, hex) {
        Ok(String::new())
    } else {
        Err(refused())
    }
}

/// Copies the loose refs below `source` into `destination`, refusing a symlink, a special file
/// or a malformed ref. Lock files are skipped, as Git skips them.
fn mirror_refs(
    source: &OwnedFd,
    destination: &Path,
    hex: usize,
    depth: usize,
    count: &mut usize,
) -> io::Result<()> {
    if depth > REF_DEPTH_CAP {
        return Err(refused());
    }
    fs::create_dir(destination)?;
    for name in list_directory(source)? {
        if name.ends_with(".lock") {
            continue;
        }
        let c = c_name(name.as_bytes())?;
        let status = stat_at(source.as_raw_fd(), &c)?;
        match kind(&status) {
            libc::S_IFDIR => {
                let child = open_at(source.as_raw_fd(), &c, DIRECTORY_FLAGS, 0)?;
                mirror_refs(&child, &destination.join(&name), hex, depth + 1, count)?;
            }
            libc::S_IFREG => {
                *count += 1;
                if *count > REF_COUNT_CAP {
                    return Err(refused());
                }
                let content = read_capped(source, &c, LINE_CAP)?;
                if !valid_loose_ref(&content, hex) {
                    return Err(refused());
                }
                fs::write(destination.join(&name), &content)?;
            }
            _ => return Err(refused()),
        }
    }
    Ok(())
}

pub(super) fn valid_loose_ref(bytes: &[u8], hex: usize) -> bool {
    line(bytes)
        .is_ok_and(|text| is_hex(text, hex) || text.strip_prefix(b"ref: ").is_some_and(is_ref_name))
}

fn check_packed_refs(
    bytes: &[u8],
    hex: usize,
    mut visitor: impl FnMut(&[u8], &[u8]),
) -> io::Result<()> {
    let header = |line: &[u8]| line.starts_with(b"# pack-refs with:");
    let mut first = true;
    check_lines(bytes, |line| {
        let entry = line.get(..hex).is_some_and(|oid| is_hex(oid, hex))
            && line.get(hex) == Some(&b' ')
            && is_ref_name(&line[hex + 1..]);
        if entry {
            visitor(&line[hex + 1..], &line[..hex]);
        }
        let valid = entry
            || (first && header(line))
            || line
                .strip_prefix(b"^")
                .is_some_and(|peeled| is_hex(peeled, hex));
        first = false;
        valid
    })
}

/// Copies the index with its modification time, so Git's racy-entry check judges the copy as it
/// would the original, and reports whether it holds a gitlink. No index is an empty one.
fn copy_index(metadata: &OwnedFd, destination: &Path, oid_len: usize) -> io::Result<bool> {
    let (bytes, status) = match read_file(metadata, c"index", INDEX_CAP) {
        Ok(read) => read,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let holds_gitlink = holds_gitlink(&bytes, oid_len).ok_or_else(refused)?;
    let copy = File::create_new(destination)?;
    io::Write::write_all(&mut &copy, &bytes)?;
    let seconds = u64::try_from(status.st_mtime).map_err(|_| refused())?;
    let nanos = u32::try_from(status.st_mtime_nsec).map_err(|_| refused())?;
    let modified = UNIX_EPOCH + Duration::new(seconds, nanos);
    copy.set_times(FileTimes::new().set_modified(modified))?;
    Ok(holds_gitlink)
}

/// Whether an index of version 2, 3 or 4 holds an entry with the gitlink mode; `None` when the
/// entries do not parse.
fn holds_gitlink(index: &[u8], oid_len: usize) -> Option<bool> {
    Some(matches!(
        index_entries(index, oid_len)?,
        IndexEntries::Gitlink
    ))
}

enum IndexEntries {
    Gitlink,
    End(usize),
}

pub(super) fn self_contained_index(index: &[u8], oid_len: usize) -> bool {
    let Some(body) = index
        .len()
        .checked_sub(oid_len)
        .and_then(|end| index.get(..end))
    else {
        return false;
    };
    let Some(IndexEntries::End(end)) = index_entries(body, oid_len) else {
        return false;
    };
    let Some(mut extensions) = body.get(end..) else {
        return false;
    };
    while !extensions.is_empty() {
        let Some(header) = extensions.first_chunk::<8>() else {
            return false;
        };
        // Lowercase extensions require interpretation, including split and sparse indexes.
        if !header[0].is_ascii_uppercase() {
            return false;
        }
        let [_, _, _, _, a, b, c, d] = *header;
        let length = u32::from_be_bytes([a, b, c, d]) as usize;
        let Some(rest) = extensions[8..].get(length..) else {
            return false;
        };
        extensions = rest;
    }
    true
}

fn index_entries(index: &[u8], oid_len: usize) -> Option<IndexEntries> {
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(index.get(at..at + 4)?.try_into().ok()?))
    };
    if index.get(..4)? != b"DIRC" {
        return None;
    }
    let version = word(4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let mut at = 12;
    for _ in 0..word(8)? {
        if word(at + 24)? & 0o170000 == GITLINK {
            return Some(IndexEntries::Gitlink);
        }
        let flags_at = at + 40 + oid_len;
        let flags = u16::from_be_bytes(index.get(flags_at..flags_at + 2)?.try_into().ok()?);
        let mut name_at = flags_at + 2;
        if version >= 3 && flags & 0x4000 != 0 {
            name_at += 2;
        }
        if version == 4 {
            // A varint prefix length, then the NUL-terminated rest of the name.
            while *index.get(name_at)? & 0x80 != 0 {
                name_at += 1;
            }
            name_at += 1;
            at = name_at + index.get(name_at..)?.iter().position(|&byte| byte == 0)? + 1;
        } else {
            let name_len = index.get(name_at..)?.iter().position(|&byte| byte == 0)?;
            at += (name_at - at + name_len + 8) & !7;
        }
    }
    Some(IndexEntries::End(at))
}

fn write_snapshot_config(
    metadata: &Metadata,
    destination: &Path,
    strict_history: bool,
) -> io::Result<Carried> {
    let common = read_capped(&metadata.common, c"config", CONFIG_CAP)?;
    if strict_history {
        reject_executable_config(&common)?;
    }
    if strict_history
        && let Some(worktree) = optional(&metadata.own, c"config.worktree", CONFIG_CAP)?
    {
        reject_executable_config(&worktree)?;
    }
    let config = Carried::parse(&common)?;
    config.write(destination)?;
    Ok(config)
}

/// Repository settings the daemon writes into the private snapshot.
struct Carried {
    version: u32,
    sha256: bool,
    booleans: Vec<(&'static str, bool)>,
}

/// Carried when their value is a valid boolean: each changes what `git status` reports.
const CARRIED_BOOLEANS: [&str; 4] = ["filemode", "ignorecase", "precomposeunicode", "symlinks"];

impl Carried {
    fn parse(bytes: &[u8]) -> io::Result<Self> {
        let text = std::str::from_utf8(bytes).map_err(|_| refused())?;
        let mut carried = Self {
            version: 0,
            sha256: false,
            booleans: Vec::new(),
        };
        let mut extensions = Vec::new();
        let mut section = String::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if let Some(header) = line.strip_prefix('[') {
                let (name, rest) = header.split_once(']').ok_or_else(refused)?;
                let rest = rest.trim();
                if !(rest.is_empty() || rest.starts_with(['#', ';'])) {
                    return Err(refused());
                }
                section = if name.contains(['"', ' ', '.']) {
                    String::new()
                } else {
                    name.to_ascii_lowercase()
                };
                continue;
            }
            if section != "core" && section != "extensions" {
                continue;
            }
            let (key, value) = match line.split_once('=') {
                Some((key, value)) => {
                    let value = value.split(['#', ';']).next().unwrap_or_default().trim();
                    (key.trim().to_ascii_lowercase(), Some(value))
                }
                None => (line.to_ascii_lowercase(), None),
            };
            if section == "extensions" {
                extensions.push((key, value.map(str::to_ascii_lowercase)));
            } else if key == "repositoryformatversion" {
                carried.version = value.and_then(|v| v.parse().ok()).ok_or_else(refused)?;
            } else if let Some(&name) = CARRIED_BOOLEANS.iter().find(|name| **name == key) {
                carried.set_boolean(name, boolean(value).ok_or_else(refused)?);
            }
        }
        if carried.version > 1 {
            return Err(refused());
        }
        for (key, value) in extensions {
            match (key.as_str(), value.as_deref()) {
                ("objectformat", Some("sha1")) | ("worktreeconfig", _) => {}
                ("objectformat", Some("sha256")) => carried.sha256 = carried.version == 1,
                ("refstorage", Some("files")) => {}
                _ if carried.version == 0 => {}
                _ => return Err(refused()),
            }
        }
        Ok(carried)
    }

    fn set_boolean(&mut self, name: &'static str, flag: bool) {
        self.booleans.retain(|(kept, _)| *kept != name);
        self.booleans.push((name, flag));
    }

    fn write(&self, destination: &Path) -> io::Result<()> {
        let file = File::create_new(destination)?;
        io::Write::write_all(&mut &file, self.render().as_bytes())
    }

    /// Hex digits in one object ID.
    fn hex_len(&self) -> usize {
        if self.sha256 { 64 } else { 40 }
    }

    fn render(&self) -> String {
        let mut config = format!(
            "[core]\n\trepositoryformatversion = {}\n\tbare = false\n",
            self.version
        );
        for (name, flag) in &self.booleans {
            config.push_str(&format!("\t{name} = {flag}\n"));
        }
        if self.sha256 {
            config.push_str("[extensions]\n\tobjectformat = sha256\n");
        }
        config
    }
}

/// A Git boolean: a key alone is true.
fn boolean(value: Option<&str>) -> Option<bool> {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None | Some("true" | "yes" | "on" | "1") => Some(true),
        Some("false" | "no" | "off" | "0" | "") => Some(false),
        _ => None,
    }
}
