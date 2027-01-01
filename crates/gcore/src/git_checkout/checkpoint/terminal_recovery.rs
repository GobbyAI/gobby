//! Durable preparation for terminal checkpoint publication.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{Mode, OFlags, mkdirat, openat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::super::snapshot::INDEX_CAP;
use super::object_import::{open_directory, open_entry, require_entry, same_directory};
use super::refs::{require_protected, require_protected_directory};
use super::terminal_branch::TerminalBranchUpdate;
use super::terminal_index::{INDEX, IndexStamp, lock_index, require_index_match};
use super::{
    CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects,
    TerminalIndexError, TerminalIndexOriginal,
};

const JOURNAL: &str = ".gobby-terminal-publication";
const PENDING: &str = "pending.json";
const ORIGINAL: &str = "original-index";
const STAGED: &str = "staged-index";
const PUBLISH: &str = "publish-index";
const RECORD_CAP: u64 = 16 * 1024;

/// The admitted run, checkout and ref transition that own a pending record.
pub struct TerminalRecoveryPlan<'a> {
    pub run_id: Uuid,
    pub worktree_id: Uuid,
    pub reference: &'a str,
    pub original: &'a CheckpointCommit,
    pub checkpoint: &'a CheckpointCommit,
}

/// An opaque handle for a durable terminal publication preparation.
pub struct TerminalRecoveryPreparation {
    journal: File,
    _pending: PendingRecovery,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryBinding {
    run_id: Uuid,
    worktree_id: Uuid,
    checkout: [(u64, u64); 4],
    reference: String,
    original: String,
    checkpoint: String,
}

impl RecoveryBinding {
    fn new(held: &HeldCheckoutGit, plan: &TerminalRecoveryPlan<'_>) -> Self {
        Self {
            run_id: plan.run_id,
            worktree_id: plan.worktree_id,
            checkout: held.identity().directory_ids(),
            reference: plan.reference.to_owned(),
            original: plan.original.as_str().to_owned(),
            checkpoint: plan.checkpoint.as_str().to_owned(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingRecovery {
    version: u8,
    binding: RecoveryBinding,
    original: Option<OriginalIndex>,
    staged: SavedFile,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OriginalIndex {
    live: IndexStamp,
    saved: SavedFile,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedFile {
    stamp: IndexStamp,
    digest: [u8; 32],
}

impl SavedFile {
    fn new(stamp: IndexStamp, bytes: &[u8]) -> Self {
        Self {
            stamp,
            digest: Sha256::digest(bytes).into(),
        }
    }
}

impl CheckpointView {
    pub async fn prepare_terminal_recovery(
        &self,
        held: &HeldCheckoutGit,
        original: &TerminalIndexOriginal,
        imported: &ImportedCheckpointObjects,
        plan: &TerminalRecoveryPlan<'_>,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalRecoveryPreparation, TerminalIndexError> {
        if plan.original != &original.tip
            || plan.checkpoint != imported.checkpoint()
            || plan.original == plan.checkpoint
            || plan.reference.strip_prefix("refs/heads/") != Some(self.checkout.current_branch())
        {
            return Err(TerminalIndexError::Conflict);
        }
        let staged = self.verified_staged_index(held, original, imported).await?;
        let (path, own) = self.protected_index(held, protected)?;
        if !same_directory(&original.own, &own) {
            return Err(TerminalIndexError::Unavailable);
        }
        let branch = self.lock_terminal_tip(
            held,
            TerminalBranchUpdate::new(plan.reference, plan.original),
            protected,
        )?;
        let _index_lock = lock_index(path)?;
        require_index_match(&own, original.index.as_ref())?;
        branch.confirm()?;

        let journal_path = path.join(JOURNAL);
        require_protected(&journal_path, protected)?;
        match mkdirat(&own, JOURNAL, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Err(TerminalIndexError::Conflict),
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let journal = open_journal(path, &own, protected)?;
        let original_copy = original
            .index
            .as_ref()
            .map(|index| {
                Ok::<_, io::Error>(OriginalIndex {
                    live: index.stamp.clone(),
                    saved: journal.write(ORIGINAL, &index.bytes)?,
                })
            })
            .transpose()?;
        let pending = PendingRecovery {
            version: 1,
            binding: RecoveryBinding::new(held, plan),
            original: original_copy,
            staged: journal.write(STAGED, &staged.bytes)?,
        };
        let encoded = serde_json::to_vec(&pending).map_err(io::Error::other)?;
        if encoded.len() as u64 > RECORD_CAP {
            return Err(TerminalIndexError::Unavailable);
        }
        journal.write(PENDING, &encoded)?;
        let prepared = held.reopen_terminal_recovery(plan, protected)?;
        if !same_directory(&journal.directory, &prepared.journal) {
            return Err(TerminalIndexError::Unavailable);
        }
        require_index_match(&own, original.index.as_ref())?;
        branch.confirm()?;
        Ok(prepared)
    }
}

impl HeldCheckoutGit {
    pub fn reopen_terminal_recovery(
        &self,
        plan: &TerminalRecoveryPlan<'_>,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalRecoveryPreparation, TerminalIndexError> {
        let (path, own) = self.open_own_directory()?;
        let journal = open_journal(path, &own, protected)?;
        require_protected(&path.join(INDEX), protected)?;
        let (encoded, _) = journal.read(PENDING, RECORD_CAP)?;
        let pending: PendingRecovery =
            serde_json::from_slice(&encoded).map_err(io::Error::other)?;
        if pending.version != 1 || pending.binding != RecoveryBinding::new(self, plan) {
            return Err(TerminalIndexError::Conflict);
        }
        journal.verify_staged(&own, &pending.staged)?;
        if let Some(original) = &pending.original {
            journal.verify(ORIGINAL, &original.saved)?;
        } else {
            match open_entry(&journal.directory, OsStr::new(ORIGINAL)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) | Err(_) => return Err(TerminalIndexError::Unavailable),
            }
        }
        journal.directory.sync_all()?;
        own.sync_all()?;
        journal.confirm(&own)?;
        self.confirm()?;
        Ok(TerminalRecoveryPreparation {
            journal: journal.directory,
            _pending: pending,
        })
    }
}

struct Journal {
    directory: File,
    owner: u32,
}

#[derive(PartialEq, Eq)]
enum AnchorLinks {
    Private,
    PublishAlias,
    LiveIndex,
}

impl Journal {
    fn confirm(&self, own: &File) -> io::Result<()> {
        require_entry(own, OsStr::new(JOURNAL), &self.directory)?;
        require_owner_only(&self.directory, self.owner, 0o700)?;
        Ok(())
    }

    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<SavedFile> {
        let mut file = File::from(openat(
            &self.directory,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        require_owner_only(&file, self.owner, 0o600)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        require_entry(&self.directory, OsStr::new(name), &file)?;
        require_owner_only(&file, self.owner, 0o600)?;
        Ok(SavedFile::new(IndexStamp::read(&file)?, bytes))
    }

    fn read(&self, name: &str, cap: u64) -> io::Result<(Vec<u8>, IndexStamp)> {
        let file = open_entry(&self.directory, OsStr::new(name))?;
        self.read_file(name, &file, cap, IndexStamp::read)
    }

    fn read_file(
        &self,
        name: &str,
        file: &File,
        cap: u64,
        read_stamp: fn(&File) -> io::Result<IndexStamp>,
    ) -> io::Result<(Vec<u8>, IndexStamp)> {
        let stamp = read_stamp(file)?;
        let metadata = require_owner_only(file, self.owner, 0o600)?;
        if !metadata.is_file() || metadata.len() > cap {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        file.take(cap + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != metadata.len() || stamp != read_stamp(file)? {
            return Err(unavailable());
        }
        file.sync_all()?;
        require_entry(&self.directory, OsStr::new(name), file)?;
        require_owner_only(file, self.owner, 0o600)?;
        Ok((bytes, stamp))
    }

    fn anchor_links(&self, own: &File, anchor: &File) -> io::Result<AnchorLinks> {
        let links = anchor.metadata()?.nlink();
        let alias = OsStr::new(PUBLISH);
        match open_entry(&self.directory, alias) {
            Ok(_) if links == 2 => {
                require_entry(&self.directory, alias, anchor)?;
                Ok(AnchorLinks::PublishAlias)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => match links {
                1 => Ok(AnchorLinks::Private),
                2 => {
                    require_entry(own, OsStr::new(INDEX), anchor)?;
                    Ok(AnchorLinks::LiveIndex)
                }
                _ => Err(unavailable()),
            },
            _ => Err(unavailable()),
        }
    }

    fn verify_staged(&self, own: &File, expected: &SavedFile) -> io::Result<()> {
        let anchor = open_entry(&self.directory, OsStr::new(STAGED))?;
        let links = self.anchor_links(own, &anchor)?;
        let (bytes, stamp) = match links {
            AnchorLinks::Private => self.read_file(STAGED, &anchor, INDEX_CAP, IndexStamp::read)?,
            AnchorLinks::PublishAlias | AnchorLinks::LiveIndex => {
                self.read_file(STAGED, &anchor, INDEX_CAP, IndexStamp::read_linked_anchor)?
            }
        };
        let stamp_matches = match links {
            AnchorLinks::Private => stamp == expected.stamp,
            AnchorLinks::PublishAlias | AnchorLinks::LiveIndex => {
                stamp.matches_after_anchor_link(&expected.stamp)
            }
        };
        if links != self.anchor_links(own, &anchor)?
            || !stamp_matches
            || Sha256::digest(&bytes).as_slice() != expected.digest
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn verify(&self, name: &str, expected: &SavedFile) -> io::Result<()> {
        let (bytes, stamp) = self.read(name, INDEX_CAP)?;
        if SavedFile::new(stamp, &bytes) != *expected {
            return Err(unavailable());
        }
        Ok(())
    }
}

fn require_owner_only(file: &File, owner: u32, mode: u32) -> io::Result<Metadata> {
    let metadata = file.metadata()?;
    if metadata.uid() != owner || metadata.mode() & 0o7777 != mode {
        return Err(unavailable());
    }
    #[cfg(target_os = "macos")]
    if crate::held_directory::has_extended_acl(file)? {
        return Err(unavailable());
    }
    Ok(metadata)
}

fn open_journal(path: &Path, own: &File, protected: &dyn Fn(&Path) -> bool) -> io::Result<Journal> {
    let path = path.join(JOURNAL);
    require_protected_directory(&path, protected)?;
    for file in [PENDING, ORIGINAL, STAGED, PUBLISH] {
        require_protected(&path.join(file), protected)?;
    }
    let directory = open_directory(own, JOURNAL)?;
    let owner = own.metadata()?.uid();
    let journal = Journal { directory, owner };
    journal.confirm(own)?;
    Ok(journal)
}

fn unavailable() -> io::Error {
    io::Error::other("terminal recovery evidence could not be confirmed")
}
