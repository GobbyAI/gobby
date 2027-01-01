use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self as at, AtFlags, Mode, OFlags};
use uuid::Uuid;

use super::{PYTHON_TIMING, acquire};

mod acl;

const ATTEMPTS: usize = 3;

/// Reapply a text edit to a fresh snapshot when an outside writer changes it.
pub fn update_text(path: &Path, change: impl FnMut(&str) -> Result<String>) -> Result<()> {
    Config::bind(path, None)?.edit(change, || Ok(()))
}

/// Edit only Codex's project trust config. An explicit file link is supported
/// when it resolves to an existing regular file owned by the selected user.
pub(crate) fn update_codex_project_config(
    home: &Path,
    change: impl FnMut(&str) -> Result<String>,
    verify: impl Fn() -> Result<()>,
) -> Result<()> {
    let owner = nix::unistd::geteuid().as_raw();
    ensure!(
        fs::metadata(home).context("inspect Codex home")?.uid() == owner,
        "Codex home has a different owner"
    );
    let directory = home.join(".codex");
    fs::create_dir_all(&directory).context("create Codex config directory")?;
    let path = directory.join("config.toml");
    Config::bind(&path, Some(owner))?.edit(change, verify)
}

type FileId = (u64, u64);

fn file_id(metadata: &Metadata) -> FileId {
    (metadata.dev(), metadata.ino())
}

struct Parent {
    requested: PathBuf,
    canonical: PathBuf,
    identity: FileId,
    held: File,
}

impl Parent {
    fn bind(path: &Path) -> Result<Self> {
        let canonical = path.canonicalize()?;
        let held = File::from(at::open(
            &canonical,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let identity = file_id(&held.metadata()?);
        Ok(Self {
            requested: path.to_path_buf(),
            canonical,
            identity,
            held,
        })
    }

    fn check(&self) -> Result<()> {
        ensure!(
            self.requested.canonicalize()? == self.canonical
                && file_id(&fs::symlink_metadata(&self.canonical)?) == self.identity,
            "config parent changed while preparing the edit"
        );
        self.check_custody().with_context(|| {
            format!(
                "verify exclusive write custody of {}",
                self.canonical.display()
            )
        })
    }

    fn check_custody(&self) -> Result<()> {
        let metadata = self.held.metadata()?;
        ensure!(
            metadata.uid() == nix::unistd::geteuid().as_raw() && metadata.mode() & 0o022 == 0,
            "config directory must be owned by the current user and writable only by its owner"
        );
        ensure!(
            !acl::acl_may_grant_write(&self.held)?,
            "config directory has an extended access control list that may grant write access"
        );
        Ok(())
    }
}

struct Config {
    alias_parent: Parent,
    alias: PathBuf,
    link: Option<FileId>,
    target_parent: Parent,
    target: PathBuf,
    owner: Option<u32>,
}

impl Config {
    fn bind(path: &Path, owner: Option<u32>) -> Result<Self> {
        let alias_parent = Parent::bind(path.parent().context("config path has no parent")?)
            .with_context(|| format!("hold parent of {}", path.display()))?;
        let alias = alias_parent
            .canonical
            .join(path.file_name().context("config path has no file name")?);
        let mut link = None;
        let mut target = alias.clone();
        if let Some(metadata) = metadata_if_present(&alias)?
            && metadata.is_symlink()
        {
            let owner =
                owner.with_context(|| format!("{} must not be a symlink", path.display()))?;
            ensure!(
                metadata.uid() == owner,
                "{} has a different owner",
                path.display()
            );
            link = Some(file_id(&metadata));
            target = alias
                .canonicalize()
                .with_context(|| format!("resolve {}", path.display()))?;
        }
        let target_parent = Parent::bind(target.parent().context("config target has no parent")?)?;
        Ok(Self {
            alias_parent,
            alias,
            link,
            target_parent,
            target,
            owner,
        })
    }

    fn check(&self) -> Result<()> {
        self.alias_parent.check()?;
        self.target_parent.check()?;
        if let Some(expected) = self.link {
            let metadata = fs::symlink_metadata(&self.alias)?;
            ensure!(
                metadata.is_symlink()
                    && file_id(&metadata) == expected
                    && self.owner == Some(metadata.uid())
                    && self.alias.canonicalize()? == self.target,
                "config link changed while preparing the edit"
            );
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<Option<Snapshot>> {
        let Some(mut file) = open_leaf(&self.target_parent, &self.target)? else {
            ensure!(self.link.is_none(), "linked config target disappeared");
            return Ok(None);
        };
        let metadata = file.metadata()?;
        require_owned_file(&metadata, self.owner)?;
        if self.owner.is_some() {
            ensure!(
                metadata.mode() & 0o022 == 0 && !acl::has_extended_acl(&file)?,
                "Codex config must be writable only by its owner and have no extended access control list"
            );
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(Some(Snapshot {
            identity: file_id(&metadata),
            mode: metadata.mode() & 0o777,
            text,
        }))
    }

    fn edit(
        &self,
        change: impl FnMut(&str) -> Result<String>,
        verify: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.edit_locked(change, verify)
            .with_context(|| format!("update {}", self.alias.display()))
    }

    fn edit_locked(
        &self,
        mut change: impl FnMut(&str) -> Result<String>,
        verify: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.check()?;
        let lock = acquire(&self.target, PYTHON_TIMING)?;
        for _ in 0..ATTEMPTS {
            self.check()?;
            let before = self.snapshot()?;
            let original = before
                .as_ref()
                .map_or("", |snapshot| snapshot.text.as_str());
            let updated = change(original)?;
            let changed = before.is_none() || updated != original;
            let mode = before.as_ref().map_or(0o600, |snapshot| snapshot.mode);
            self.check()?;
            let staged = changed
                .then(|| PendingWrite::new(&self.target_parent, &self.target, &updated, mode))
                .transpose()?;
            let backup = self.stage_backup(before.as_ref().filter(|_| changed))?;
            verify()?;
            lock.check()?;
            self.check()?;
            if before != self.snapshot()? {
                continue;
            }
            if let Some(backup) = backup {
                if self.backup_state(&backup.write.destination)? != backup.previous {
                    continue;
                }
                backup.write.publish()?;
                verify()?;
                lock.check()?;
                self.check()?;
                if before != self.snapshot()? {
                    continue;
                }
            }
            if let Some(staged) = staged {
                staged.publish()?;
            }
            return Ok(());
        }
        bail!("config changed during each update attempt; retry the operation")
    }

    fn stage_backup(&self, original: Option<&Snapshot>) -> Result<Option<PendingBackup<'_>>> {
        let Some(original) = original.filter(|_| self.owner.is_some()) else {
            return Ok(None);
        };
        let destination = self.alias.with_extension("toml.bak");
        ensure!(
            destination != self.target,
            "Codex config link points at its backup path"
        );
        let previous = self.backup_state(&destination)?;
        let mode = previous.as_ref().map_or(0o600, |state| state.mode & 0o600);
        let write = PendingWrite::new(&self.alias_parent, &destination, &original.text, mode)?;
        Ok(Some(PendingBackup { write, previous }))
    }

    fn backup_state(&self, path: &Path) -> Result<Option<BackupState>> {
        let Some(file) = open_leaf(&self.alias_parent, path).context("open Codex config backup")?
        else {
            return Ok(None);
        };
        let metadata = file.metadata()?;
        require_owned_file(&metadata, self.owner)?;
        ensure!(
            !acl::has_extended_acl(&file)?,
            "replacing the Codex config backup would discard its access control list"
        );
        Ok(Some(BackupState {
            identity: file_id(&metadata),
            mode: metadata.mode() & 0o777,
        }))
    }
}

fn open_leaf(parent: &Parent, path: &Path) -> Result<Option<File>> {
    let name = path.file_name().context("config path has no file name")?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match at::openat(&parent.held, name, flags, Mode::empty()) {
        Ok(file) => Ok(Some(File::from(file))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn metadata_if_present(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn require_owned_file(metadata: &Metadata, owner: Option<u32>) -> Result<()> {
    ensure!(metadata.is_file(), "expected a regular config file");
    ensure!(
        owner.is_none_or(|uid| metadata.uid() == uid),
        "config file has a different owner"
    );
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    identity: FileId,
    mode: u32,
    text: String,
}

#[derive(PartialEq, Eq)]
struct BackupState {
    identity: FileId,
    mode: u32,
}

struct PendingBackup<'a> {
    write: PendingWrite<'a>,
    previous: Option<BackupState>,
}

struct PendingWrite<'a> {
    parent: &'a Parent,
    temporary: OsString,
    destination: PathBuf,
    published: bool,
}

impl<'a> PendingWrite<'a> {
    fn new(parent: &'a Parent, destination: &Path, text: &str, mode: u32) -> Result<Self> {
        let temporary = OsString::from(format!(".gobby-{}.tmp", Uuid::new_v4().simple()));
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(at::openat(
            &parent.held,
            &temporary,
            flags,
            Mode::RUSR | Mode::WUSR,
        )?);
        let write = Self {
            parent,
            temporary,
            destination: destination.to_path_buf(),
            published: false,
        };
        ensure!(
            !acl::has_extended_acl(&file)?,
            "staged config or backup inherited an extended access control list"
        );
        file.write_all(text.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        Ok(write)
    }

    fn publish(mut self) -> Result<()> {
        let name: &OsStr = self
            .destination
            .file_name()
            .context("config destination has no file name")?;
        at::renameat(&self.parent.held, &self.temporary, &self.parent.held, name)
            .with_context(|| format!("replace {}", self.destination.display()))?;
        self.published = true;
        Ok(())
    }
}

impl Drop for PendingWrite<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = at::unlinkat(&self.parent.held, &self.temporary, AtFlags::empty());
        }
    }
}
