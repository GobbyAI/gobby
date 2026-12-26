//! A verified logical backup of the hub database, and its restore into an allowed target.

use std::future::Future;
use std::path::{Path, PathBuf};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use uuid::Uuid;

pub mod target;

use target::Target;

/// The dump inside a backup directory.
pub const DUMP_NAME: &str = "gobby.dump";
/// The dump until the backup is complete. A directory without [`DUMP_NAME`] is no backup.
pub const PARTIAL_NAME: &str = "gobby.dump.partial";
/// What was dumped, and the dump's checksum.
pub const METADATA_NAME: &str = "metadata.json";
/// The checksums of the dump and of the metadata, in the format of `shasum`.
pub const SUMS_NAME: &str = "SHA256SUMS";

/// What a database says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inspection {
    pub server_version: String,
    pub pg_search: bool,
    pub pgaudit: bool,
    pub pgcrypto: bool,
}

/// The work on the database itself. Errors are fixed texts, because a driver's error can hold
/// the address or row values.
pub trait Database {
    fn inspect(
        &self,
        database_url: &str,
    ) -> impl Future<Output = Result<Inspection, String>> + Send;

    /// Drops the database, whoever is connected, and creates it empty.
    fn reset(&self, database_url: &str) -> impl Future<Output = Result<(), String>> + Send;

    /// Releases a maintenance epoch that the restored data carries.
    fn release_restored_epoch(
        &self,
        database_url: &str,
    ) -> impl Future<Output = Result<Option<Uuid>, String>> + Send;
}

/// The database that an allowed target names.
pub struct HubDatabase;

impl Database for HubDatabase {
    async fn inspect(&self, _database_url: &str) -> Result<Inspection, String> {
        Err(not_ported())
    }

    async fn reset(&self, _database_url: &str) -> Result<(), String> {
        Err(not_ported())
    }

    async fn release_restored_epoch(&self, _database_url: &str) -> Result<Option<Uuid>, String> {
        Err(not_ported())
    }
}

/// A finished backup.
#[derive(Debug, PartialEq, Eq)]
pub struct Backup {
    pub directory: PathBuf,
    pub dump_sha256: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions {
    /// Replace the whole database.
    pub clean: bool,
    /// Accept a dump without a recorded checksum.
    pub allow_unverified: bool,
}

/// A finished restore.
#[derive(Debug, PartialEq, Eq)]
pub struct Restored {
    pub dump_sha256: String,
    pub sha256_verified: bool,
    pub released_epoch: Option<Uuid>,
    pub inspection: Inspection,
}

/// The backup and restore of the database that one Gobby home names.
pub struct PostgresBackup {
    pub home: PathBuf,
    pub environment: ProviderEnvironment,
}

impl PostgresBackup {
    pub fn new(home: PathBuf, environment: ProviderEnvironment) -> Self {
        Self { home, environment }
    }

    /// The database of the bootstrap file, when it is an allowed target.
    pub async fn target(&self) -> Result<Target, String> {
        Err(not_ported())
    }

    /// Dumps the database into `output`, or into a new directory under the home.
    pub async fn backup(
        &self,
        _database: &impl Database,
        _output: Option<&Path>,
        _cancel: &CancelSignal,
    ) -> Result<Backup, String> {
        Err(not_ported())
    }

    /// Restores a dump, or the dump of a backup directory. No daemon can start before the last
    /// write is done.
    pub async fn restore(
        &self,
        _database: &impl Database,
        _source: &Path,
        _options: RestoreOptions,
        _cancel: &CancelSignal,
    ) -> Result<Restored, String> {
        Err(not_ported())
    }
}

fn not_ported() -> String {
    "postgres backup and restore are not ported yet".into()
}
