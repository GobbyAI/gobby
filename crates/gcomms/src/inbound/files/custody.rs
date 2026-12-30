use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ATTACHMENT_SHA256_KEY, AttachmentError, AttachmentRecord, StoredInboundAttachment};
use crate::adapter::{AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment};
use crate::inbound::voice::VoiceSnapshot;
use crate::model::{CommsMessage, Direction};

const ROOT_NAME: &str = "comms_attachments";
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const READ_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

pub struct AttachmentRoot {
    home_parent: File,
    home_name: PathBuf,
    home: File,
    root: File,
    path: PathBuf,
    owner: u32,
}

impl AttachmentRoot {
    pub fn open(files_home: &Path) -> Result<Self, AttachmentError> {
        let home_name = files_home
            .file_name()
            .filter(|_| files_home.is_absolute())
            .ok_or(AttachmentError::Refused)?;
        let parent = files_home.parent().ok_or(AttachmentError::Refused)?;
        // Ancestors above the configured files home are outside the custody boundary.
        let home_parent = File::from(fs::open(parent, DIRECTORY, Mode::empty()).map_err(refusal)?);
        let home = open_dir(&home_parent, home_name).map_err(refusal)?;
        let root_name = OsStr::new(ROOT_NAME);
        let root = open_dir(&home, root_name).map_err(refusal)?;
        let owner = rustix::process::geteuid().as_raw();
        verify_fetch_component(&home_parent, home_name, &home, owner, false)?;
        verify_fetch_component(&home, root_name, &root, owner, true)?;
        Ok(Self {
            home_parent,
            home_name: PathBuf::from(home_name),
            home,
            root,
            path: files_home.join(ROOT_NAME),
            owner,
        })
    }

    pub fn read_snapshot(
        &self,
        attachment: &AttachmentRecord,
        parent: &CommsMessage,
        consumer_channel: Uuid,
        max_bytes: u64,
    ) -> Result<Vec<u8>, AttachmentError> {
        if parent.id != attachment.message_id
            || parent.channel_id != consumer_channel
            || parent.direction != Direction::Inbound
            || attachment.size_bytes > max_bytes
        {
            return Err(AttachmentError::Refused);
        }
        let digest = parent
            .metadata_json
            .get(ATTACHMENT_SHA256_KEY)
            .and_then(|record| record.get(attachment.id.to_string()))
            .and_then(Value::as_str)
            .filter(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or(AttachmentError::Refused)?;
        let file =
            AdmittedFile::open_in(&self.root, &self.path, Path::new(&attachment.local_path))?;
        let bytes = file.read(max_bytes)?;
        if bytes.len() as u64 != attachment.size_bytes
            || hex::encode(Sha256::digest(&bytes)) != digest
        {
            return Err(AttachmentError::Refused);
        }
        Ok(bytes)
    }

    pub(in crate::inbound) async fn capture(
        self: &Arc<Self>,
        adapter: &dyn ChannelAdapter,
        attachments: &[InboundAttachment],
        cap: u64,
        capture_voice: bool,
    ) -> Result<CapturedAttachments, AttachmentError> {
        let mut staging = Staging::create(Arc::clone(self))?;
        let mut files = Vec::with_capacity(attachments.len());
        let mut voice = None;
        for attachment in attachments {
            staging.verify_fetch_path()?;
            let name = staging.next_name();
            let path = self.path.join(&staging.name).join(&name);
            let fetched = adapter
                .fetch_attachment(attachment, &path, cap)
                .await
                .map_err(|error| match error {
                    AdapterError::Transient(_) => AttachmentError::Failed(None),
                    _ => AttachmentError::Refused,
                })?;
            (staging, files, voice) = tokio::task::spawn_blocking(move || {
                let mut staging = staging;
                let (file, snapshot) =
                    staging.publish(&name, fetched, cap, capture_voice && voice.is_none())?;
                files.push(file);
                Ok::<_, AttachmentError>((staging, files, voice.or(snapshot)))
            })
            .await
            .map_err(|_| AttachmentError::Failed(None))??;
        }
        Ok(CapturedAttachments {
            staging,
            files,
            voice,
        })
    }
}

pub(in crate::inbound) struct CapturedAttachments {
    staging: Staging,
    pub files: Vec<StoredInboundAttachment>,
    pub voice: Option<VoiceSnapshot>,
}

impl CapturedAttachments {
    pub fn keep(mut self) {
        self.staging.keep = true;
    }
}

struct Staging {
    root: Arc<AttachmentRoot>,
    name: String,
    directory: File,
    files: Vec<String>,
    keep: bool,
}

impl Staging {
    fn create(root: Arc<AttachmentRoot>) -> Result<Self, AttachmentError> {
        let name = Uuid::new_v4().to_string();
        fs::mkdirat(&root.root, name.as_str(), Mode::from_bits_truncate(0o700)).map_err(failure)?;
        let directory = match open_dir(&root.root, OsStr::new(&name)) {
            Ok(directory) => directory,
            Err(error) => {
                let _ = fs::unlinkat(&root.root, name.as_str(), AtFlags::REMOVEDIR);
                return Err(failure(error));
            }
        };
        Ok(Self {
            root,
            name,
            directory,
            files: Vec::new(),
            keep: false,
        })
    }

    fn verify_fetch_path(&self) -> Result<(), AttachmentError> {
        let root = &self.root;
        verify_fetch_component(
            &root.home_parent,
            root.home_name.as_os_str(),
            &root.home,
            root.owner,
            false,
        )?;
        verify_fetch_component(
            &root.home,
            OsStr::new(ROOT_NAME),
            &root.root,
            root.owner,
            true,
        )?;
        verify_fetch_component(
            &root.root,
            OsStr::new(&self.name),
            &self.directory,
            root.owner,
            true,
        )
    }

    fn next_name(&mut self) -> String {
        let name = Uuid::new_v4().to_string();
        self.files.push(name.clone());
        name
    }

    fn publish(
        &mut self,
        fetched_name: &str,
        fetched: FetchedAttachment,
        cap: u64,
        capture_voice: bool,
    ) -> Result<(StoredInboundAttachment, Option<VoiceSnapshot>), AttachmentError> {
        let source = open_regular(&self.directory, OsStr::new(fetched_name))?;
        let bytes = read_bounded(source, cap)?;
        let name = Uuid::new_v4().to_string();
        let mut snapshot = File::from(
            fs::openat(
                &self.directory,
                name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .map_err(failure)?,
        );
        self.files.push(name.clone());
        snapshot.write_all(&bytes).map_err(failure)?;
        snapshot.sync_all().map_err(failure)?;
        fs::unlinkat(&self.directory, fetched_name, AtFlags::empty()).map_err(failure)?;
        verify_snapshot_locator(
            &self.root.root,
            OsStr::new(&self.name),
            &self.directory,
            OsStr::new(&name),
            &snapshot,
        )?;
        let path = self.root.path.join(&self.name).join(&name);
        let local_path = path.to_str().ok_or(AttachmentError::Refused)?.to_owned();
        let file = StoredInboundAttachment {
            id: Uuid::new_v4(),
            filename: fetched.filename,
            content_type: fetched.content_type,
            local_path,
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
        };
        let voice = (capture_voice
            && file
                .content_type
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("audio/")))
        .then(|| VoiceSnapshot {
            bytes,
            mime: file.content_type.clone(),
        });
        Ok((file, voice))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        for file in &self.files {
            if fs::unlinkat(&self.directory, file.as_str(), AtFlags::empty()).is_err() {
                let _ = fs::unlinkat(&self.directory, file.as_str(), AtFlags::REMOVEDIR);
            }
        }
        if entry_matches(
            &self.root.root,
            OsStr::new(&self.name),
            &self.directory,
            FileType::Directory,
        )
        .is_ok()
        {
            let _ = fs::unlinkat(&self.root.root, self.name.as_str(), AtFlags::REMOVEDIR);
        }
    }
}

pub(super) fn verify_fetch_component(
    parent: &File,
    name: &OsStr,
    held: &File,
    effective_uid: u32,
    private: bool,
) -> Result<(), AttachmentError> {
    let entry = entry_matches(parent, name, held, FileType::Directory).map_err(refusal)?;
    let forbidden = if private { 0o077 } else { 0o022 };
    if entry.st_uid != effective_uid || entry.st_mode & forbidden != 0 {
        return Err(AttachmentError::Refused);
    }
    Ok(())
}

pub(super) fn verify_snapshot_locator(
    root: &File,
    staging_name: &OsStr,
    staging: &File,
    file_name: &OsStr,
    snapshot: &File,
) -> Result<(), AttachmentError> {
    entry_matches(root, staging_name, staging, FileType::Directory).map_err(failure)?;
    entry_matches(staging, file_name, snapshot, FileType::RegularFile).map_err(failure)?;
    Ok(())
}

fn entry_matches(parent: &File, name: &OsStr, held: &File, kind: FileType) -> Result<Stat, Errno> {
    let entry = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let handle = fs::fstat(held)?;
    if FileType::from_raw_mode(entry.st_mode) != kind
        || (entry.st_dev, entry.st_ino) != (handle.st_dev, handle.st_ino)
    {
        return Err(Errno::INVAL);
    }
    Ok(entry)
}

fn open_dir(parent: &File, name: &OsStr) -> Result<File, Errno> {
    fs::openat(parent, name, DIRECTORY | OFlags::NOFOLLOW, Mode::empty()).map(File::from)
}

fn open_regular(directory: &File, name: &OsStr) -> Result<File, AttachmentError> {
    let file = fs::openat(directory, name, READ_FILE, Mode::empty())
        .map(File::from)
        .map_err(|error| match error {
            Errno::LOOP | Errno::NOTDIR | Errno::NXIO => AttachmentError::Refused,
            // Some Unix filesystems reject the open itself for special objects. This lookup
            // can only refuse a failed open. An admitted file always uses its own descriptor.
            _ if fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|entry| {
                FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile
            }) =>
            {
                AttachmentError::Refused
            }
            _ => AttachmentError::Failed(None),
        })?;
    if FileType::from_raw_mode(fs::fstat(&file).map_err(failure)?.st_mode) != FileType::RegularFile
    {
        return Err(AttachmentError::Refused);
    }
    Ok(file)
}

fn read_bounded(file: File, max_bytes: u64) -> Result<Vec<u8>, AttachmentError> {
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| AttachmentError::Failed(error.raw_os_error()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(AttachmentError::Refused);
    }
    Ok(bytes)
}

fn refusal<T>(_: T) -> AttachmentError {
    AttachmentError::Refused
}
fn failure<T>(_: T) -> AttachmentError {
    AttachmentError::Failed(None)
}

/// An admitted regular file, kept open until consumed.
pub struct AdmittedFile(File);

impl AdmittedFile {
    pub fn open(root: &Path, absolute_path: &Path) -> Result<Self, AttachmentError> {
        if !root.is_absolute() {
            return Err(AttachmentError::Refused);
        }
        let directory = File::from(
            fs::open(root, DIRECTORY | OFlags::NOFOLLOW, Mode::empty()).map_err(refusal)?,
        );
        Self::open_in(&directory, root, absolute_path)
    }

    fn open_in(
        root: &File,
        root_path: &Path,
        absolute_path: &Path,
    ) -> Result<Self, AttachmentError> {
        let root_bytes = root_path.as_os_str().as_bytes();
        let root_end = root_bytes
            .iter()
            .rposition(|&byte| byte != b'/')
            .map_or(0, |end| end + 1);
        let root_bytes = &root_bytes[..root_end];
        let relative = absolute_path
            .as_os_str()
            .as_bytes()
            .strip_prefix(root_bytes)
            .and_then(|tail| tail.strip_prefix(b"/"))
            .ok_or(AttachmentError::Refused)?;
        let components: Vec<_> = relative.split(|&byte| byte == b'/').collect();
        if components
            .iter()
            .any(|part| matches!(*part, b"" | b"." | b".."))
        {
            return Err(AttachmentError::Refused);
        }
        let (leaf, directories) = components.split_last().ok_or(AttachmentError::Refused)?;
        let mut parent = None;
        for directory in directories {
            parent = Some(
                open_dir(
                    parent.as_ref().unwrap_or(root),
                    OsStr::from_bytes(directory),
                )
                .map_err(refusal)?,
            );
        }
        open_regular(parent.as_ref().unwrap_or(root), OsStr::from_bytes(leaf))
            .map(Self)
            .map_err(refusal)
    }

    /// At most `max_bytes` from the held handle: [`AttachmentError::Refused`] when the file
    /// holds more, [`AttachmentError::Failed`] when the read itself fails.
    pub fn read(self, max_bytes: u64) -> Result<Vec<u8>, AttachmentError> {
        read_bounded(self.0, max_bytes)
    }

    /// Read a file whose held identity has exactly the supplied pathname and no hard links.
    /// Use this when the pathname is also the key of a record protecting the bytes.
    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    pub fn read_named(self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, AttachmentError> {
        if fs::fstat(&self.0).map_err(refusal)?.st_nlink != 1 {
            return Err(AttachmentError::Refused);
        }
        #[cfg(target_vendor = "apple")]
        let held = PathBuf::from(OsStr::from_bytes(
            fs::getpath(&self.0).map_err(refusal)?.as_bytes(),
        ));
        #[cfg(target_os = "linux")]
        let held = {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", self.0.as_raw_fd())).map_err(refusal)?
        };
        if held.as_os_str() != path.as_os_str() {
            return Err(AttachmentError::Refused);
        }
        self.read(max_bytes)
    }

    /// Refuse pathname-keyed reads on platforms without the held-path check.
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    pub fn read_named(self, _: &Path, _: u64) -> Result<Vec<u8>, AttachmentError> {
        Err(AttachmentError::Refused)
    }
}
