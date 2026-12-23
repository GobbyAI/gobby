//! Exact-retry recovery of a worktree create. A keyed create publishes a witness under its
//! checkout lock once Git has verified the add. A detached replay of the same spool key, from the
//! same owner, may later adopt that checkout or complete its pending steps, but only while the
//! witness still names this exact checkout: the same paths, branch and commit, and the same
//! `(dev, ino, birth time)` instance of the checkout, its `.git` file and its Git admin folder.
//!
//! Every witness read and write goes through descriptors opened without following a final
//! link, and each identity comes from `fstat` on those descriptors.

use std::fs::{DirBuilder, File, Metadata};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, fsync, openat, renameat, unlinkat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    LocalScope, LocalWorktrees, Registry, branch_ref, checkout_head, checkout_lock, launch_git,
    path_text, refusal, registration,
};
use crate::hook_handlers::worktree::{
    CreateCheckout, Effect, Recovery, Stage, WitnessUpdate, WorktreeFailure,
};
use crate::nodes::agents::removal_lock::RemovalLock;

const VERSION: u32 = 1;
/// A witness authorizes nothing after this long; the next locked access removes it.
const LIFETIME: TimeDelta = TimeDelta::hours(24);
const READ_LIMIT: u64 = 64 * 1024;

/// One filesystem object's instance. A null birth time makes the witness invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    dev: u64,
    ino: u64,
    btime_ns: Option<i64>,
}

impl Instance {
    fn of(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            btime_ns: metadata
                .created()
                .ok()
                .and_then(|born| born.duration_since(UNIX_EPOCH).ok())
                .and_then(|born| i64::try_from(born.as_nanos()).ok()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instances {
    checkout: Instance,
    git_file: Instance,
    admin: Instance,
}

impl Instances {
    fn born(&self) -> bool {
        [self.checkout, self.git_file, self.admin]
            .iter()
            .all(|instance| instance.btime_ns.is_some())
    }
}

/// Which steps of the create have finished.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stages {
    pub row: bool,
    pub setup: bool,
    pub pin: bool,
}

impl Stages {
    fn set(&mut self, stage: Stage) {
        match stage {
            Stage::Row => self.row = true,
            Stage::Setup => self.setup = true,
            Stage::Pin => self.pin = true,
        }
    }

    fn done(self) -> bool {
        self.row && self.setup && self.pin
    }
}

/// The witness file: `<witnesses>/<hex sha256 of the checkout path>.json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    version: u32,
    spool_key: String,
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    repo: PathBuf,
    path: PathBuf,
    branch: String,
    commit: String,
    instances: Instances,
    stages: Stages,
    created_at: String,
}

impl Witness {
    fn age(&self) -> Option<TimeDelta> {
        let created = DateTime::parse_from_rfc3339(&self.created_at).ok()?;
        Some(Utc::now() - created.with_timezone(&Utc))
    }

    fn expired(&self) -> bool {
        self.age().is_some_and(|age| age >= LIFETIME)
    }

    /// Whether this delivery is the one the witness names: its key, its owner, and the same
    /// repository, path, branch and commit.
    fn names<R>(
        &self,
        local: &LocalWorktrees<'_, R>,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
    ) -> bool {
        let owner = local.scope.owner;
        self.version == VERSION
            && self.spool_key == recovery.spool_key
            && self.machine == owner.machine
            && self.project == owner.project
            && Some(self.session) == owner.session
            && self.repo == local.scope.repository
            && self.path == request.path
            && self.branch == request.name
            && self.commit == request.base.commit
            && self.age().is_some_and(|age| age >= TimeDelta::zero())
    }
}

/// The witness folder, opened without following a link and proven owner-only.
pub(super) struct Folder(File);

/// A failed witness publication.
enum Unpublished {
    /// Nothing this attempt installed remains.
    Absent(WorktreeFailure),
    /// The witness was installed and could not be withdrawn, so it may remain.
    Uncertain(WorktreeFailure),
}

impl Folder {
    /// `None` when the folder does not exist and `create` is false.
    fn open(path: &Path, create: bool) -> Effect<Option<Self>> {
        if create {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|_| refusal("Witness folder could not be created"))?;
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let folder = match openat(CWD, path, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(_) => return Err(refusal("Witness folder could not be opened")),
        };
        let metadata = folder
            .metadata()
            .map_err(|_| refusal("Witness folder could not be checked"))?;
        if !metadata.is_dir() || metadata.uid() != daemon_uid() || metadata.mode() & 0o7777 != 0o700
        {
            return Err(refusal("Witness folder is not owner-only"));
        }
        Ok(Some(Self(folder)))
    }

    /// `None` when no witness exists at `name`.
    fn read(&self, name: &str) -> Effect<Option<Witness>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match openat(&self.0, name, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(refusal("Witness could not be opened")),
        };
        let metadata = file
            .metadata()
            .map_err(|_| refusal("Witness could not be checked"))?;
        if !metadata.is_file()
            || metadata.uid() != daemon_uid()
            || metadata.mode() & 0o7777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(refusal("Witness is not an owner-only file"));
        }
        let bytes = read_bounded(file)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| refusal("Witness is invalid"))
    }

    /// Write `witness` at `name` through an exclusive temporary file and a rename.
    fn write(&self, name: &str, witness: &Witness) -> Effect<()> {
        self.install(name, witness)?;
        self.sync()
    }

    /// Publish a new witness. A failure before the rename leaves `name` untouched. Once the rename
    /// has landed, a failed folder sync withdraws the witness; when the withdrawal fails too, the
    /// witness may remain and the publication is uncertain.
    fn publish_witness(
        &self,
        name: &str,
        witness: &Witness,
        sync: impl FnOnce(&Self) -> Effect<()>,
        withdraw: impl FnOnce(&Self, &str) -> Effect<()>,
    ) -> Result<(), Unpublished> {
        self.install(name, witness).map_err(Unpublished::Absent)?;
        let Err(error) = sync(self) else {
            return Ok(());
        };
        withdraw(self, name).map_err(|cleanup| {
            Unpublished::Uncertain(WorktreeFailure(format!("{error}; {cleanup}")))
        })?;
        Err(Unpublished::Absent(error))
    }

    /// Install `witness` at `name` by renaming an exclusive temporary file over it. A failure
    /// removes only the temporary file.
    fn install(&self, name: &str, witness: &Witness) -> Effect<()> {
        if !witness.instances.born() {
            return Err(refusal("Checkout birth time is unavailable"));
        }
        let bytes = serde_json::to_vec(witness).map_err(|_| refusal("Witness is invalid"))?;
        let staged = format!(".{name}.{}.tmp", Uuid::new_v4());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = openat(&self.0, staged.as_str(), flags, Mode::from_raw_mode(0o600))
            .map(File::from)
            .map_err(|_| refusal("Witness could not be created"))?;
        let written = file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| refusal("Witness could not be written"))
            .and_then(|()| {
                renameat(&self.0, staged.as_str(), &self.0, name)
                    .map_err(|_| refusal("Witness could not be published"))
            });
        if written.is_err() {
            let _ = unlinkat(&self.0, staged.as_str(), AtFlags::empty());
        }
        written
    }

    fn remove(&self, name: &str) -> Effect<()> {
        match unlinkat(&self.0, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => self.sync(),
            Err(_) => Err(refusal("Witness could not be removed")),
        }
    }

    fn sync(&self) -> Effect<()> {
        fsync(&self.0).map_err(|_| refusal("Witness folder could not be synced"))
    }
}

fn daemon_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn read_bounded(file: File) -> Effect<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(READ_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| refusal("Checkout identity could not be read"))?;
    if bytes.len() as u64 > READ_LIMIT {
        return Err(refusal("Checkout identity file is too large"));
    }
    Ok(bytes)
}

fn witness_name(path: &Path) -> Effect<String> {
    let digest = Sha256::digest(path_text(path)?.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{hex}.json"))
}

/// Open `name` under `at` without following a final link, and prove the descriptor is the
/// object at `path` right now.
fn open_at(at: &File, name: &str, path: &Path, folder: bool) -> Effect<(File, Metadata)> {
    let kind = if folder {
        OFlags::DIRECTORY
    } else {
        OFlags::NONBLOCK
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | kind;
    let file = openat(at, name, flags, Mode::empty())
        .map(File::from)
        .map_err(|_| refusal("Checkout identity could not be opened"))?;
    proven(file, path, folder)
}

fn open_path(path: &Path) -> Effect<(File, Metadata)> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = openat(CWD, path, flags, Mode::empty())
        .map(File::from)
        .map_err(|_| refusal("Checkout identity could not be opened"))?;
    proven(file, path, true)
}

fn proven(file: File, path: &Path, folder: bool) -> Effect<(File, Metadata)> {
    let metadata = file
        .metadata()
        .map_err(|_| refusal("Checkout identity could not be checked"))?;
    let current = std::fs::symlink_metadata(path)
        .map_err(|_| refusal("Checkout identity could not be checked"))?;
    let kind = if folder {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !kind || current.dev() != metadata.dev() || current.ino() != metadata.ino() {
        return Err(refusal("Checkout identity changed"));
    }
    Ok((file, metadata))
}

/// The path a `gitdir` pointer names, resolved against `base` when relative, links resolved.
fn pointed(text: &[u8], prefix: &str, base: &Path) -> Effect<PathBuf> {
    let text = std::str::from_utf8(text).map_err(|_| refusal("Checkout identity is invalid"))?;
    let named = text
        .trim_end_matches(['\n', '\r'])
        .strip_prefix(prefix)
        .filter(|named| !named.is_empty())
        .ok_or_else(|| refusal("Checkout identity is invalid"))?;
    std::fs::canonicalize(base.join(named))
        .map_err(|_| refusal("Checkout identity could not be resolved"))
}

/// The instances of the checkout at `checkout`, once its `.git` file and its admin folder's
/// `gitdir` name each other.
fn capture(checkout: &Path) -> Effect<Captured> {
    let (folder, checkout_metadata) = open_path(checkout)?;
    let git_path = checkout.join(".git");
    let (git_file, git_metadata) = open_at(&folder, ".git", &git_path, false)?;
    let admin_path = pointed(&read_bounded(git_file)?, "gitdir: ", checkout)?;
    let (admin, admin_metadata) = open_path(&admin_path)?;
    let back_path = admin_path.join("gitdir");
    let (back, _) = open_at(&admin, "gitdir", &back_path, false)?;
    if pointed(&read_bounded(back)?, "", &admin_path)? != git_path {
        return Err(refusal(
            "Checkout and its Git registration do not name each other",
        ));
    }
    Ok(Captured {
        instances: Instances {
            checkout: Instance::of(&checkout_metadata),
            git_file: Instance::of(&git_metadata),
            admin: Instance::of(&admin_metadata),
        },
        admin: admin_path,
    })
}

/// A checkout's instances and the canonical path of its Git admin folder.
struct Captured {
    instances: Instances,
    admin: PathBuf,
}

/// The canonical admin path of the checkout at `checkout`, once it is still the instance
/// `instances` names and, when `admin` is bound, still has that admin folder path.
fn prove_at(checkout: &Path, instances: &Instances, admin: Option<&Path>) -> Effect<PathBuf> {
    let captured = capture(checkout)?;
    if captured.instances != *instances || admin.is_some_and(|admin| admin != captured.admin) {
        return Err(refusal("Checkout instance differs from its witness"));
    }
    Ok(captured.admin)
}

/// A replay's hold on a witnessed checkout: the checkout lock, held from the witness read until
/// the witness is consumed or the replay stops.
pub struct Recovering {
    _lock: RemovalLock,
    folder: Folder,
    name: String,
    witness: Witness,
    /// The canonical admin folder path captured at open, under the lock.
    admin: PathBuf,
}

impl Recovering {
    pub fn stages(&self) -> Stages {
        self.witness.stages
    }

    /// Prove the checkout is still the instance the witness names, with the admin folder path
    /// captured at open.
    pub fn prove(&self) -> Effect<()> {
        prove_at(
            &self.witness.path,
            &self.witness.instances,
            Some(&self.admin),
        )
        .map(drop)
    }

    /// Record a finished step. A failed write leaves the step pending, and each step is
    /// idempotent, so a later replay runs it again.
    pub fn mark(&mut self, stage: Stage) -> Effect<()> {
        let mut stages = self.witness.stages;
        stages.set(stage);
        let previous = std::mem::replace(&mut self.witness.stages, stages);
        let written = self.folder.write(&self.name, &self.witness);
        if written.is_err() {
            self.witness.stages = previous;
        }
        written
    }

    /// Whether setup's effects are already present: the checkout's project metadata equals the
    /// source's, and its isolation marker names this project, repository and commit.
    pub fn setup_present(&self, request: &CreateCheckout<'_>) -> bool {
        let metadata = Path::new(".gobby/project.json");
        let same_metadata = match (
            std::fs::read(request.project.repo.join(metadata)),
            std::fs::read(request.path.join(metadata)),
        ) {
            (Ok(source), Ok(copy)) => source == copy,
            _ => false,
        };
        let marker_path = request.path.join(".gobby/isolation.json");
        let marker = std::fs::symlink_metadata(&marker_path)
            .ok()
            .filter(Metadata::is_file)
            .and_then(|_| std::fs::read(&marker_path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let field = |key: &str| {
            marker
                .as_ref()
                .and_then(|marker| marker.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        same_metadata
            && field("parent_project_id") == Some(self.witness.project.to_string())
            && field("parent_project_path").as_deref() == self.witness.repo.to_str()
            && field("base_commit").as_deref() == Some(self.witness.commit.as_str())
    }

    pub fn consume(self) -> Effect<()> {
        self.folder.remove(&self.name)
    }
}

impl LocalScope<'_> {
    /// Create the checkout. For a keyed delivery with a bound session, publish its witness
    /// under the same checkout lock once Git has verified the add. A failed publication that
    /// left no witness is logged and the create goes on unwitnessed, so a retry refuses as
    /// before. An uncertain publication fails the create closed: Git's add is undone, so a
    /// witness that may remain names a checkout instance that no longer exists, and every later
    /// locked access refuses it.
    pub(crate) fn create_witnessed_checkout(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
        _lock: RemovalLock,
    ) -> Effect<()> {
        self.create_publishing(request, recovery, Folder::sync, Folder::remove)
    }

    fn create_publishing(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
        sync: impl FnOnce(&Folder) -> Effect<()>,
        withdraw: impl FnOnce(&Folder, &str) -> Effect<()>,
    ) -> Effect<()> {
        let mut uncertain = None;
        let created = self.create_checkout_with(request, launch_git, |repo, reference| {
            let created = registration(repo, request.path)?
                .ok_or_else(|| refusal("Created checkout registration is unavailable"))?;
            let head = checkout_head(repo, request.path, &created)?;
            if created.branch.as_deref() != Some(reference) || head != request.base.commit {
                return Err(refusal("Created checkout differs from selected commit"));
            }
            let Some(recovery) = recovery else {
                return Ok(());
            };
            match self.publish(request, recovery, sync, withdraw) {
                Ok(()) => Ok(()),
                Err(Unpublished::Absent(_error)) => {
                    tracing::warn!(target: "gobby.hooks", "WORKTREE_CREATE recovery witness was not published");
                    Ok(())
                }
                Err(Unpublished::Uncertain(error)) => {
                    uncertain = Some(error);
                    Err(refusal("Recovery witness publication is uncertain"))
                }
            }
        });
        match uncertain {
            None => created,
            Some(error) => {
                let undo = created.err().and_then(|undone| {
                    undone
                        .0
                        .split_once("; cleanup failed: ")
                        .map(|(_, c)| c.to_owned())
                });
                Err(WorktreeFailure(match undo {
                    None => format!(
                        "Recovery witness publication is uncertain, so the checkout was undone: {error}"
                    ),
                    Some(cleanup) => format!(
                        "Recovery witness publication is uncertain: {error}; cleanup failed: {cleanup}"
                    ),
                }))
            }
        }
    }

    fn publish(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
        sync: impl FnOnce(&Folder) -> Effect<()>,
        withdraw: impl FnOnce(&Folder, &str) -> Effect<()>,
    ) -> Result<(), Unpublished> {
        let Some(session) = self.owner.session else {
            return Ok(());
        };
        let witness = Witness {
            version: VERSION,
            spool_key: recovery.spool_key.to_owned(),
            machine: self.owner.machine,
            project: self.owner.project,
            session,
            repo: self.repository.to_owned(),
            path: request.path.to_owned(),
            branch: request.name.to_owned(),
            commit: request.base.commit.clone(),
            instances: capture(request.path)
                .map_err(Unpublished::Absent)?
                .instances,
            stages: Stages::default(),
            created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        };
        let folder = Folder::open(recovery.witnesses, true)
            .and_then(|folder| folder.ok_or_else(|| refusal("Witness folder could not be opened")))
            .map_err(Unpublished::Absent)?;
        let name = witness_name(request.path).map_err(Unpublished::Absent)?;
        folder.publish_witness(&name, &witness, sync, withdraw)
    }
}

impl<R: Registry> LocalWorktrees<'_, R> {
    pub fn create_witnessed_checkout(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
    ) -> Effect<()> {
        let lock = self.scope.lock_for_create(request)?;
        self.scope
            .create_witnessed_checkout(request, recovery, lock)
    }

    #[cfg(test)]
    pub(super) fn create_publishing(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
        sync: impl FnOnce(&Folder) -> Effect<()>,
        withdraw: impl FnOnce(&Folder, &str) -> Effect<()>,
    ) -> Effect<()> {
        let _lock = self.scope.lock_for_create(request)?;
        self.scope
            .create_publishing(request, recovery, sync, withdraw)
    }

    /// Record a first run's finished step on its own witness, consuming it once every step
    /// has finished, or remove it after the checkout was rolled back. A witness of another key
    /// or owner is left alone.
    pub fn record_witness(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
        update: WitnessUpdate,
    ) -> Effect<()> {
        let _lock = checkout_lock(request.path)?;
        let Some(folder) = Folder::open(recovery.witnesses, false)? else {
            return Ok(());
        };
        let name = witness_name(request.path)?;
        let Some(mut witness) = folder.read(&name)? else {
            return Ok(());
        };
        if witness.spool_key != recovery.spool_key
            || Some(witness.session) != self.scope.owner.session
            || witness.path != request.path
        {
            return Ok(());
        }
        match update {
            WitnessUpdate::Done(stage) => {
                witness.stages.set(stage);
                if witness.stages.done() {
                    folder.remove(&name)
                } else {
                    folder.write(&name, &witness)
                }
            }
            WitnessUpdate::Discard => folder.remove(&name),
        }
    }

    /// Take the checkout lock and the witness that authorizes this detached replay to recover
    /// `request`. `None` when the delivery has no such authority or no witness exists; an
    /// expired witness is removed. An error means a witness exists that names something else.
    pub fn open_recovery(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
    ) -> Effect<Option<Recovering>> {
        if !recovery.detached_replay || self.scope.owner.session.is_none() {
            return Ok(None);
        }
        self.scope.check_create_request(request)?;
        let lock = checkout_lock(request.path)?;
        let Some(folder) = Folder::open(recovery.witnesses, false)? else {
            return Ok(None);
        };
        let name = witness_name(request.path)?;
        let Some(witness) = folder.read(&name)? else {
            return Ok(None);
        };
        if witness.expired() {
            folder.remove(&name)?;
            return Ok(None);
        }
        if !witness.names(self, request, recovery) || !witness.instances.born() {
            return Err(refusal("Witness names another delivery or checkout"));
        }
        let admin = prove_at(&witness.path, &witness.instances, None)?;
        let held = Recovering {
            _lock: lock,
            folder,
            name,
            witness,
            admin,
        };
        self.check_registration(request)?;
        Ok(Some(held))
    }

    /// The checkout's Git registration holds the request's branch at its commit, unlocked.
    pub(super) fn check_registration(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        let repo = self.scope.repository;
        let expected = branch_ref(repo, request.name)?;
        let entry = registration(repo, request.path)?
            .ok_or_else(|| refusal("Checkout registration unavailable"))?;
        if entry.branch.as_deref() != Some(expected.as_str())
            || checkout_head(repo, request.path, &entry)? != request.base.commit
        {
            return Err(refusal("Checkout does not match its pinned branch"));
        }
        Ok(())
    }

    /// Insert the row of a proven partial create, refusing any conflicting row or occupant.
    pub fn adopt(&self, held: &Recovering, request: &CreateCheckout<'_>) -> Effect<Uuid> {
        held.prove()?;
        self.registry.adopt(self.scope.owner, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn witness(btime_ns: Option<i64>) -> Witness {
        let instance = Instance {
            dev: 1,
            ino: 2,
            btime_ns,
        };
        Witness {
            version: VERSION,
            spool_key: "fixture-key".into(),
            machine: Uuid::from_u128(1),
            project: Uuid::from_u128(2),
            session: Uuid::from_u128(3),
            repo: "/fixture/repo".into(),
            path: "/fixture/checkout".into(),
            branch: "feat/x".into(),
            commit: "0".repeat(40),
            instances: Instances {
                checkout: instance,
                git_file: instance,
                admin: instance,
            },
            stages: Stages::default(),
            created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        }
    }

    fn names(folder: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(folder)
            .expect("a readable witness folder")
            .map(|entry| entry.expect("a folder entry").file_name())
            .collect()
    }

    #[test]
    fn no_witness_is_published_without_birth_time() {
        let temp = tempfile::tempdir().expect("an isolated folder");
        let path = temp.path().join("witnesses");
        let folder = Folder::open(&path, true)
            .expect("an owner-only folder")
            .expect("a created folder");

        let error = folder
            .write("unborn.json", &witness(None))
            .expect_err("a witness without birth time is refused");
        assert_eq!(error.0, "Checkout birth time is unavailable");
        assert!(names(&path).is_empty(), "nothing was written");

        folder
            .write("born.json", &witness(Some(7)))
            .expect("a witness with birth time is written");
        assert_eq!(names(&path), ["born.json"]);
        let read = folder
            .read("born.json")
            .expect("a readable witness")
            .expect("a present witness");
        assert_eq!(read.instances.admin.btime_ns, Some(7));
    }

    /// Plan §2: a publication whose rename landed before its folder sync failed is withdrawn,
    /// so the failed publication leaves no witness to authorize adoption.
    #[test]
    fn a_publication_whose_folder_sync_fails_is_withdrawn() {
        let temp = tempfile::tempdir().expect("an isolated folder");
        let path = temp.path().join("witnesses");
        let folder = Folder::open(&path, true)
            .expect("an owner-only folder")
            .expect("a created folder");

        let published = folder.publish_witness(
            "published.json",
            &witness(Some(7)),
            |folder| {
                let renamed = folder.read("published.json").expect("a readable witness");
                assert!(renamed.is_some(), "the rename landed first");
                Err(refusal("Witness folder could not be synced"))
            },
            Folder::remove,
        );

        let Err(Unpublished::Absent(error)) = published else {
            panic!("a withdrawn publication leaves nothing");
        };
        assert_eq!(error.0, "Witness folder could not be synced");
        assert!(
            names(&path).is_empty(),
            "the published witness was withdrawn"
        );
        let republished = folder.publish_witness(
            "published.json",
            &witness(Some(7)),
            Folder::sync,
            Folder::remove,
        );
        assert!(republished.is_ok(), "a synced publication stands");
        assert_eq!(names(&path), ["published.json"]);
    }

    /// A publication that fails before its rename leaves an existing witness at the name
    /// byte-identical.
    #[test]
    fn a_publication_failing_before_its_rename_leaves_an_existing_witness() {
        let temp = tempfile::tempdir().expect("an isolated folder");
        let path = temp.path().join("witnesses");
        let folder = Folder::open(&path, true)
            .expect("an owner-only folder")
            .expect("a created folder");
        folder
            .write("existing.json", &witness(Some(7)))
            .expect("an existing witness");
        let before = std::fs::read(path.join("existing.json")).expect("its bytes");

        let published = folder.publish_witness(
            "existing.json",
            &witness(None),
            |_| panic!("nothing was renamed to sync"),
            |_, _| panic!("nothing was renamed to withdraw"),
        );

        let Err(Unpublished::Absent(error)) = published else {
            panic!("a pre-rename failure installs nothing");
        };
        assert_eq!(error.0, "Checkout birth time is unavailable");
        assert_eq!(names(&path), ["existing.json"]);
        assert_eq!(
            std::fs::read(path.join("existing.json")).expect("its bytes"),
            before
        );
    }

    /// A rename whose folder sync and withdrawal both fail leaves the publication uncertain,
    /// naming both failures.
    #[test]
    fn a_publication_that_cannot_be_withdrawn_is_uncertain() {
        let temp = tempfile::tempdir().expect("an isolated folder");
        let path = temp.path().join("witnesses");
        let folder = Folder::open(&path, true)
            .expect("an owner-only folder")
            .expect("a created folder");

        let published = folder.publish_witness(
            "published.json",
            &witness(Some(7)),
            |_| Err(refusal("Witness folder could not be synced")),
            |_, _| Err(refusal("Witness could not be removed")),
        );

        let Err(Unpublished::Uncertain(error)) = published else {
            panic!("a witness that may remain is uncertain");
        };
        assert_eq!(
            error.0,
            "Witness folder could not be synced; Witness could not be removed"
        );
        assert_eq!(names(&path), ["published.json"], "the witness may remain");
    }

    /// A checkout whose `.git` file names `admin`, and whose `admin/gitdir` names it back.
    fn linked(root: &Path, admin: &Path) -> PathBuf {
        let checkout = root.join("checkout");
        std::fs::create_dir(&checkout).expect("a checkout folder");
        std::fs::create_dir(admin).expect("an admin folder");
        let git_file = checkout.join(".git");
        std::fs::write(&git_file, format!("gitdir: {}\n", admin.display())).expect(".git");
        std::fs::write(admin.join("gitdir"), format!("{}\n", git_file.display())).expect("gitdir");
        checkout
    }

    /// Plan §2, disposition A: the admin folder path captured at open is bound for the replay;
    /// a move that keeps every instance tuple still refuses.
    #[test]
    fn a_moved_admin_folder_with_the_same_instances_is_refused() {
        let temp = tempfile::tempdir().expect("an isolated folder");
        let root = temp.path().canonicalize().expect("a canonical root");
        let (admin, moved) = (root.join("admin"), root.join("moved"));
        let checkout = linked(&root, &admin);
        let captured = capture(&checkout).expect("a linked checkout");
        assert_eq!(captured.admin, admin);

        std::fs::rename(&admin, &moved).expect("the admin folder moves");
        // Rewritten in place: the `.git` file keeps its instance.
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", moved.display()),
        )
        .expect(".git");

        assert_eq!(
            prove_at(&checkout, &captured.instances, None).expect("every tuple still matches"),
            moved
        );
        let error = prove_at(&checkout, &captured.instances, Some(&captured.admin))
            .expect_err("the bound admin path differs");
        assert_eq!(error.0, "Checkout instance differs from its witness");
    }

    #[test]
    fn a_witness_without_birth_time_is_never_born() {
        assert!(!witness(None).instances.born());
        assert!(witness(Some(0)).instances.born());
    }
}
