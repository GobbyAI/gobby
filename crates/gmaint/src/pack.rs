//! One archive that moves an installation to another machine.

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod archive {
    use std::path::Path;

    use gobby_core::child::CancelSignal;

    use crate::files_archive::HomeClaim;
    use crate::postgres_backup::{Database, PostgresBackup, RestoreOptions};

    pub struct Locations<'a> {
        pub home: &'a Path,
        pub files_home: &'a Path,
        pub project_gobby: &'a Path,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("Pack archive is unavailable")]
    pub struct ArchiveError;

    pub struct PackArchive<'a>(&'a HomeClaim);

    impl<'a> PackArchive<'a> {
        pub fn create(_: &Locations<'_>, _: &Path, _: &'a HomeClaim) -> Result<Self, ArchiveError> {
            Err(ArchiveError)
        }

        pub fn append_home(&mut self, _: &Path) -> Result<(), ArchiveError> {
            Err(ArchiveError)
        }

        pub fn append_files_home(&mut self) -> Result<(), ArchiveError> {
            Err(ArchiveError)
        }

        pub fn publish(self) -> Result<(), ArchiveError> {
            let Self(_claim) = self;
            Err(ArchiveError)
        }
    }

    #[derive(Debug)]
    pub struct UnpackPlan(());

    impl UnpackPlan {
        pub fn prepare(_: &Locations<'_>, _: &Path, _: bool) -> Result<Self, ArchiveError> {
            Err(ArchiveError)
        }

        pub fn apply(self, _: &HomeClaim) -> Result<(), ArchiveError> {
            Err(ArchiveError)
        }

        pub async fn restore_postgres(
            &self,
            _: &HomeClaim,
            _: &PostgresBackup,
            _: &impl Database,
            _: RestoreOptions,
            _: &CancelSignal,
        ) -> Result<bool, ArchiveError> {
            Err(ArchiveError)
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub use archive::{ArchiveError, Locations, PackArchive, UnpackPlan};
