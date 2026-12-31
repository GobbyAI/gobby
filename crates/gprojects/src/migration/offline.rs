//! Files migration from the installed CLI with no attachment-locator store.

use std::fs::File;
use std::path::{Path, PathBuf};

use gobby_core::bootstrap::{
    FilesHomeError, RunMode, parse_files_home_view, parse_hub_database_bootstrap, private,
};
use gobby_core::pid_file::maintenance_at;
use rustix::fs::{Mode, OFlags, openat};
use rustix::io::Errno;

use super::supported::{Progress, apply_held, finish};
use super::{MigrationError, MigrationReport};
use crate::migration_publish::Directory;

type Result<T> = std::result::Result<T, MigrationError>;

/// A daemon home held from bootstrap admission through singleton acquisition and migration.
pub struct OfflineMigration {
    home: Directory,
}

impl OfflineMigration {
    /// Admit the bootstrap of the selected home and resolve the migration destination.
    pub fn prepare(home: &Path) -> Result<Self> {
        let home = Directory::open(&home.canonicalize()?)?;
        // Match the CLI's validation and remote refusal before claiming the lock.
        let _ = destination(&home)?;
        Ok(Self { home })
    }

    /// Acquire the maintenance singleton and move the legacy files under that claim.
    pub fn run(self) -> Result<MigrationReport> {
        self.home.check()?;
        let _claim = maintenance_at::claim(self.home.file(), self.home.path())?.ok_or_else(|| {
            MigrationError::refusal(
                "daemon_running",
                "cannot migrate while the hub daemon or another maintenance campaign is running",
            )
        })?;
        self.home.check()?;
        // The bootstrap can change while the same home remains in place.
        let destination = destination(&self.home)?.ok_or_else(|| {
            MigrationError::refusal(
                "missing_files_home",
                "files_home is not configured on this daemon",
            )
        })?;

        let mut progress = Progress::default();
        let result = apply_held(Some(&self.home), &destination, &mut progress).map(|_| ());
        finish(progress, result)
    }
}

fn destination(home: &Directory) -> Result<Option<PathBuf>> {
    let file = match openat(
        home.file(),
        "bootstrap.yaml",
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(MigrationError::refusal("bootstrap", error)),
    };
    let contents = private::read_legacy_contents(file)
        .map_err(|error| MigrationError::refusal("bootstrap", error))?;
    let bootstrap = parse_hub_database_bootstrap(&contents)
        .map_err(|_| invalid_bootstrap())?
        .ok_or_else(|| {
            MigrationError::refusal("bootstrap", "bootstrap.yaml must contain a YAML mapping")
        })?;
    if bootstrap.mode == RunMode::Node {
        return Err(MigrationError::refusal(
            "remote_target",
            "files migrate is hub-local only",
        ));
    }

    let view = match parse_files_home_view(&contents) {
        Ok(view) => view,
        Err(FilesHomeError::Invalid(detail))
            if matches!(
                detail.as_str(),
                "files_home is required for datastore_mode: local"
                    | "files_home must be a string"
                    | "files_home must be an absolute path without ~"
                    | "files_home must not be a filesystem root"
            ) =>
        {
            return Err(MigrationError::refusal("bootstrap", detail));
        }
        Err(_) => return Err(invalid_bootstrap()),
    };
    if let Some(files) = &view.files_home {
        let files = files.canonicalize().unwrap_or_else(|_| files.to_path_buf());
        for name in ["personal", "projects"] {
            let subtree = home.path().join(name);
            let subtree = subtree.canonicalize().unwrap_or(subtree);
            if files.starts_with(&subtree) || subtree.starts_with(&files) {
                return Err(MigrationError::refusal(
                    "overlap",
                    "files_home must be disjoint from $GOBBY_HOME/personal, $GOBBY_HOME/projects",
                ));
            }
        }
    }
    Ok(view.files_home)
}

fn invalid_bootstrap() -> MigrationError {
    MigrationError::refusal("bootstrap", "could not read a valid bootstrap.yaml")
}
