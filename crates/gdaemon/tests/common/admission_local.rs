use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

/// The break-glass credential the fixture homes hold: 43 URL-safe characters, the shape
/// Python publishes.
pub(crate) const BREAK_GLASS: &str = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCD";

/// A Gobby home holding a break-glass credential file.
pub(crate) struct CredentialHome {
    dir: tempfile::TempDir,
}

impl CredentialHome {
    /// A home with no credential file.
    pub(crate) fn empty() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a temporary gobby home"),
        }
    }

    /// A home whose owner-only credential file holds `contents`.
    pub(crate) fn new(contents: &str) -> Self {
        let home = Self::empty();
        home.write(contents);
        home
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn credential(&self) -> PathBuf {
        self.dir.path().join("break_glass")
    }

    fn write(&self, contents: &str) {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.credential())
            .expect("create the credential file");
        file.write_all(contents.as_bytes())
            .expect("write the credential file");
    }

    /// Replaces the credential with a new inode holding `contents`.
    pub(crate) fn replace(&self, contents: &str) {
        std::fs::remove_file(self.credential()).expect("remove the credential file");
        self.write(contents);
    }

    pub(crate) fn chmod(&self, mode: u32) {
        std::fs::set_permissions(self.credential(), std::fs::Permissions::from_mode(mode))
            .expect("change the credential's mode");
    }

    /// Puts a FIFO in the credential's place.
    pub(crate) fn mkfifo(&self) {
        let path =
            CString::new(self.credential().as_os_str().as_bytes()).expect("a path without NUL");
        // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
        let status = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(status, 0, "create the fifo");
    }
}
