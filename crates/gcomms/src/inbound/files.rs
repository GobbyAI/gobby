//! Confinement and bounded reads for communications attachments.

use std::path::Path;

use uuid::Uuid;

use crate::model::CommsMessage;

pub const ATTACHMENT_SHA256_KEY: &str = "attachment_sha256";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredInboundAttachment {
    pub id: Uuid,
    pub filename: String,
    pub content_type: String,
    pub local_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Attachment columns loaded from storage before verifying the owning message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRecord {
    pub id: Uuid,
    pub message_id: Uuid,
    pub local_path: String,
    pub size_bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error("attachment refused")]
    Refused,
    #[error("attachment unavailable")]
    Failed,
}

pub struct AttachmentRoot;

impl AttachmentRoot {
    pub fn open(_files_home: &Path) -> Result<Self, AttachmentError> {
        Ok(Self)
    }

    pub fn read_snapshot(
        &self,
        _attachment: &AttachmentRecord,
        _parent: &CommsMessage,
        _consumer_channel: Uuid,
        _max_bytes: u64,
    ) -> Result<Vec<u8>, AttachmentError> {
        Err(AttachmentError::Refused)
    }
}

#[cfg(all(test, unix))]
fn verify_snapshot_locator(
    _root: &std::fs::File,
    _staging_name: &std::ffi::OsStr,
    _staging: &std::fs::File,
    _file_name: &std::ffi::OsStr,
    _snapshot: &std::fs::File,
) -> Result<(), AttachmentError> {
    Ok(())
}

#[cfg(all(test, unix))]
fn verify_fetch_component(
    _parent: &std::fs::File,
    _name: &std::ffi::OsStr,
    _held: &std::fs::File,
    _effective_uid: u32,
    _private: bool,
) -> Result<(), AttachmentError> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsStr;
    use std::fs::{File, Permissions, create_dir, rename, set_permissions, write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use super::{AttachmentError, verify_fetch_component, verify_snapshot_locator};

    fn private_root() -> (tempfile::TempDir, File, File) {
        let home = tempfile::tempdir().unwrap();
        let home_fd = File::open(home.path()).unwrap();
        let root_path = home.path().join("comms_attachments");
        create_dir(&root_path).unwrap();
        set_permissions(&root_path, Permissions::from_mode(0o700)).unwrap();
        let root_fd = File::open(&root_path).unwrap();
        (home, home_fd, root_fd)
    }

    #[test]
    fn fetch_gate_refuses_a_root_owned_by_another_uid() {
        let (_home, home_fd, root_fd) = private_root();
        let root_name = OsStr::new("comms_attachments");
        let owner = root_fd.metadata().unwrap().uid();
        verify_fetch_component(&home_fd, root_name, &root_fd, owner, true)
            .expect("admit the private root owned by the effective UID");

        // Model a different daemon UID without elevating the test process.
        assert!(
            matches!(
                verify_fetch_component(&home_fd, root_name, &root_fd, owner ^ 1, true),
                Err(AttachmentError::Refused)
            ),
            "refuse a root with a foreign owner"
        );
    }

    #[test]
    fn fetch_gate_refuses_a_nonprivate_staging_directory() {
        let (home, _home_fd, root_fd) = private_root();
        let owner = root_fd.metadata().unwrap().uid();
        let staging_name = OsStr::new("staging");
        let staging_path = home.path().join("comms_attachments").join(staging_name);
        create_dir(&staging_path).unwrap();
        set_permissions(&staging_path, Permissions::from_mode(0o700)).unwrap();
        let staging_fd = File::open(&staging_path).unwrap();
        verify_fetch_component(&root_fd, staging_name, &staging_fd, owner, true)
            .expect("admit private staging before the provider fetch");
        for mode in [0o720, 0o702, 0o740, 0o704] {
            set_permissions(&staging_path, Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(
                    verify_fetch_component(&root_fd, staging_name, &staging_fd, owner, true),
                    Err(AttachmentError::Refused)
                ),
                "refuse staging with mode {mode:o} before the provider fetch"
            );
        }
    }

    #[test]
    fn publication_checks_staging_identity_before_the_snapshot_leaf() {
        let home = tempfile::tempdir().unwrap();
        let root = File::open(home.path()).unwrap();
        let path = home.path().join("staging");
        create_dir(&path).unwrap();
        let staging = File::open(&path).unwrap();
        write(path.join("snapshot"), b"fixture").unwrap();
        let snapshot = File::open(path.join("snapshot")).unwrap();
        let staging_name = OsStr::new("staging");
        let file_name = OsStr::new("snapshot");
        verify_snapshot_locator(&root, staging_name, &staging, file_name, &snapshot)
            .expect("publish only a matching locator");

        let renamed = home.path().join("renamed");
        rename(&path, &renamed).unwrap();
        symlink(renamed, &path).unwrap();
        assert!(
            matches!(
                verify_snapshot_locator(&root, staging_name, &staging, file_name, &snapshot),
                Err(AttachmentError::Failed)
            ),
            "a staging link must refuse before inspecting the leaf even when it leads to the original file"
        );
    }
}

pub struct AdmittedFile;

impl AdmittedFile {
    pub fn open(_root: &Path, _absolute_path: &Path) -> Result<Self, AttachmentError> {
        Err(AttachmentError::Refused)
    }

    pub fn read(self, _max_bytes: u64) -> Result<Vec<u8>, AttachmentError> {
        Err(AttachmentError::Refused)
    }
}
