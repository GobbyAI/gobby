//! A verified logical backup of the hub database, and its restore into an allowed target.

use std::ffi::OsString;
use std::fs::File;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use gobby_core::bootstrap::postgres_database_url_from_bootstrap_file;
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::degradation::{redact_database_diagnostic, redact_database_url};
use gobby_core::pid_file::{
    MaintenanceAdmission, MaintenanceClaimError, require_maintenance_claim,
};
use serde_json::json;
use tokio_postgres::Config;
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use crate::files_archive::HomeClaim;
use crate::hub_backup::integrity::{digest_reader, open_exclusive_binary, open_regular_binary};
use crate::hub_backup::rehearsal::RehearsalProfile;
use crate::services::docker_guard::{Docker, DockerError, Invocation, value};

mod files;
pub(crate) mod hub;
pub mod target;

pub use hub::HubDatabase;
use target::Target;

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod claim_tests;

/// The dump inside a backup directory.
pub const DUMP_NAME: &str = "gobby.dump";
/// The dump until the backup is complete. A directory without [`DUMP_NAME`] is no backup.
pub const PARTIAL_NAME: &str = "gobby.dump.partial";
/// What was dumped, and the dump's checksum.
pub const METADATA_NAME: &str = "metadata.json";
/// The checksums of the dump and of the metadata, in the format of `shasum`.
pub const SUMS_NAME: &str = "SHA256SUMS";

const DUMP_LIMIT_ENV: &str = "GOBBY_POSTGRES_DUMP_TIMEOUT_SECONDS";
const TRANSFER_LIMIT: Duration = Duration::from_secs(600);
const LIST_LIMIT: Duration = Duration::from_secs(120);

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
    /// The address without its password.
    pub target: String,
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

pub(crate) enum RestoreDigest {
    Sidecar {
        allow_unverified: bool,
    },
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    Manifest {
        sha256: String,
        size_bytes: u64,
    },
}

pub(crate) struct PreparedRestore {
    archive: File,
    dump_sha256: String,
    sha256_verified: bool,
}

impl PostgresBackup {
    pub fn new(home: PathBuf, environment: ProviderEnvironment) -> Self {
        Self { home, environment }
    }

    /// The database of the bootstrap file, when it is an allowed target.
    pub async fn target(&self) -> Result<Target, String> {
        self.target_at(&self.home).await
    }

    /// Admit the bootstrap target and retain the checked rehearsal sources when present.
    pub async fn hub_backup_target(
        &self,
        database_url: String,
    ) -> Result<(Target, Option<RehearsalProfile>), String> {
        target::resolve_with_profile(&self.home, &self.environment, database_url).await
    }

    async fn target_at(&self, home: &Path) -> Result<Target, String> {
        // The error could quote the file, which holds the password.
        let path = self
            .environment
            .get(std::ffi::OsStr::new(
                gobby_core::bootstrap::BOOTSTRAP_PATH_ENV,
            ))
            .map_or_else(
                || gobby_core::bootstrap::bootstrap_path_in(home),
                PathBuf::from,
            );
        let database_url = postgres_database_url_from_bootstrap_file(&path)
            .map_err(
                |_| "Unable to resolve PostgreSQL bootstrap DSN: bootstrap.yaml cannot be read",
            )?
            .ok_or(
                "PostgreSQL bootstrap DSN is not configured. Run `gobby postgres install` \
                     first.",
            )?;
        target::resolve(home, &self.environment, database_url).await
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    pub(crate) fn environment(&self) -> &ProviderEnvironment {
        &self.environment
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    pub(crate) async fn target_with_claim(&self, claim: &HomeClaim) -> Result<Target, String> {
        self.target_at(self.checked_home(Some(claim))?).await
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    pub(crate) async fn explicit_target(
        &self,
        claim: &HomeClaim,
        database_url: &str,
    ) -> Result<Target, String> {
        let home = self.checked_home(Some(claim))?;
        target::resolve(home, &self.environment, database_url.to_owned()).await
    }

    /// Dumps the database into `output`, or into a new directory under the home.
    pub async fn backup(
        &self,
        database: &impl Database,
        output: Option<&Path>,
        cancel: &CancelSignal,
    ) -> Result<Backup, String> {
        self.backup_with_claim(
            database,
            output,
            cancel,
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            None,
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            None,
        )
        .await
    }

    pub(crate) async fn backup_with_claim(
        &self,
        database: &impl Database,
        output: Option<&Path>,
        cancel: &CancelSignal,
        #[cfg(any(target_os = "linux", target_vendor = "apple"))] claim: Option<&HomeClaim>,
        #[cfg(any(target_os = "linux", target_vendor = "apple"))] captured_database_url: Option<
            &str,
        >,
    ) -> Result<Backup, String> {
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        let home = self.checked_home(claim)?;
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let home = self.home.as_path();
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        let target = if let Some(database_url) = captured_database_url {
            let claim =
                claim.ok_or("A maintenance claim is required for the captured bootstrap")?;
            self.explicit_target(claim, database_url).await?
        } else {
            self.target_at(home).await?
        };
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let target = self.target_at(home).await?;
        let limit = self.dump_limit()?;
        let docker = self.docker()?;
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        let _claim = claim.is_none().then(|| self.claim()).transpose()?;
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let _claim = self.claim()?;
        let given = output.map_or_else(
            || {
                let name = Utc::now().format("%Y%m%d-%H%M%S").to_string();
                home.join("backups").join("postgres").join(name)
            },
            Path::to_path_buf,
        );
        let directory = files::private_directory(&given)?;
        let inspection = database.inspect(&target.database_url).await?;

        let partial = directory.join(PARTIAL_NAME);
        let dump = open_exclusive_binary(&partial).map_err(unwritten)?;
        // Opened before the first byte, so that the list check and the checksum read this file.
        let archive = open_regular_binary(&partial).map_err(unwritten)?;
        let (user, name) = account(&target)?;
        let args = [
            "exec",
            &target.container,
            "pg_dump",
            "-U",
            &user,
            "-d",
            &name,
            "-Fc",
            "--no-owner",
        ];
        let output = dump.try_clone().map_err(unwritten)?;
        self.exec(&docker, &args, limit, cancel, None, Some(output))
            .await
            .map_err(|failure| {
                failure.shown_for_database("Docker pg_dump", &target.database_url)
            })?;
        dump.sync_all().map_err(unwritten)?;
        self.check_archive(&docker, &target, &archive, cancel)
            .await?;
        let dump_sha256 = files::digest(&archive).await?;

        // The keys are in alphabetical order, as Python writes them.
        let metadata = json!({
            "created_at": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
            "database_name": name,
            "dump_file": DUMP_NAME,
            "dump_format": "custom",
            "dump_sha256": dump_sha256,
            "format_version": 1,
            "gobby_version": env!("CARGO_PKG_VERSION"),
            "pg_search_present": inspection.pg_search,
            "pgaudit_present": inspection.pgaudit,
            "pgcrypto_present": inspection.pgcrypto,
            "source_dsn_redacted": redact_database_url(&target.database_url),
            "source_postgres_version": inspection.server_version,
        });
        let metadata = format!("{metadata:#}\n");
        let (metadata_sha256, _) = digest_reader(metadata.as_bytes()).map_err(unwritten)?;
        let sums = format!("{dump_sha256}  {DUMP_NAME}\n{metadata_sha256}  {METADATA_NAME}\n");
        files::write_private(&directory.join(METADATA_NAME), metadata.as_bytes())
            .map_err(unwritten)?;
        files::write_private(&directory.join(SUMS_NAME), sums.as_bytes()).map_err(unwritten)?;
        if files::recorded_digest(&directory)?.as_ref() != Some(&dump_sha256) {
            return Err("PostgreSQL backup SHA256SUMS does not match dump checksum".into());
        }
        files::publish(&directory, &partial).map_err(unwritten)?;
        Ok(Backup {
            directory: given,
            dump_sha256,
        })
    }

    /// Restores a dump, or the dump of a backup directory. No daemon can start before the last
    /// write is done.
    pub async fn restore(
        &self,
        database: &impl Database,
        source: &Path,
        options: RestoreOptions,
        cancel: &CancelSignal,
    ) -> Result<Restored, String> {
        self.restore_with_claim(
            database,
            source,
            options,
            cancel,
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            None,
        )
        .await
    }

    pub(crate) async fn restore_with_claim(
        &self,
        database: &impl Database,
        source: &Path,
        options: RestoreOptions,
        cancel: &CancelSignal,
        #[cfg(any(target_os = "linux", target_vendor = "apple"))] claim: Option<&HomeClaim>,
    ) -> Result<Restored, String> {
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        let home = self.checked_home(claim)?;
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let home = self.home.as_path();
        let target = self.target_at(home).await?;
        let docker = self.docker()?;
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        let _claim = claim.is_none().then(|| self.claim()).transpose()?;
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let _claim = self.claim()?;
        let dump_path = if source.is_dir() {
            source.join(DUMP_NAME)
        } else {
            source.to_path_buf()
        };
        let prepared = self
            .prepare_restore(
                home,
                &target,
                &docker,
                &dump_path,
                RestoreDigest::Sidecar {
                    allow_unverified: options.allow_unverified,
                },
                cancel,
            )
            .await?;
        if cancel.is_cancelled() {
            return Err("PostgreSQL restore was interrupted before any change".into());
        }
        self.apply_restore(database, &target, &docker, prepared, options.clean, cancel)
            .await
    }

    pub(crate) async fn prepare_restore(
        &self,
        home: &Path,
        target: &Target,
        docker: &Docker,
        dump_path: &Path,
        digest: RestoreDigest,
        cancel: &CancelSignal,
    ) -> Result<PreparedRestore, String> {
        if dump_path
            .file_name()
            .is_some_and(|name| name == PARTIAL_NAME)
        {
            return Err(format!(
                "PostgreSQL dump is incomplete: {}",
                dump_path.display()
            ));
        }
        let dump = files::open_plain(dump_path)?
            .ok_or_else(|| format!("PostgreSQL dump not found: {}", dump_path.display()))?;
        let (expected, size): (Option<String>, Option<u64>) = match digest {
            RestoreDigest::Sidecar { allow_unverified } => {
                let expected = files::recorded_digest(dump_path.parent().unwrap_or(Path::new("")))?;
                if expected.is_none() && !allow_unverified {
                    return Err(format!(
                        "PostgreSQL dump is missing trusted checksum sidecar metadata. Place \
                         {METADATA_NAME} or {SUMS_NAME} beside the dump, or rerun with \
                         --allow-unverified to restore without SHA256 verification."
                    ));
                }
                (expected, None)
            }
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            RestoreDigest::Manifest { sha256, size_bytes } => (Some(sha256), Some(size_bytes)),
        };
        let home = home.to_owned();
        let archive = tokio::task::spawn_blocking(move || files::snapshot(dump, &home))
            .await
            .map_err(|_| "PostgreSQL dump cannot be copied")?
            .map_err(|error| format!("PostgreSQL dump cannot be copied: {error}"))?;
        if let Some(size) = size {
            let actual = archive
                .metadata()
                .map_err(|_| "PostgreSQL dump cannot be read")?
                .len();
            if size != actual {
                return Err("PostgreSQL dump size mismatch".into());
            }
        }
        let dump_sha256 = files::digest(&archive).await?;
        if let Some(expected) = &expected
            && *expected != dump_sha256
        {
            return Err(format!(
                "PostgreSQL dump checksum mismatch: expected {expected}, got {dump_sha256}"
            ));
        }
        self.check_archive(docker, target, &archive, cancel).await?;
        Ok(PreparedRestore {
            archive,
            dump_sha256,
            sha256_verified: expected.is_some(),
        })
    }

    pub(crate) async fn apply_restore(
        &self,
        database: &impl Database,
        target: &Target,
        docker: &Docker,
        prepared: PreparedRestore,
        clean: bool,
        cancel: &CancelSignal,
    ) -> Result<Restored, String> {
        let incomplete = |text: String| {
            format!(
                "{text}. The target database is incomplete: run the restore again with --clean."
            )
        };
        if clean {
            database
                .reset(&target.database_url)
                .await
                .map_err(incomplete)?;
        }
        let (user, name) = account(target)?;
        let args = [
            "exec",
            "-i",
            "-e",
            "PGOPTIONS=-c event_triggers=off",
            &target.container,
            "pg_restore",
            "--no-owner",
            "-U",
            &user,
            "-d",
            &name,
        ];
        let input = files::rewound(&prepared.archive)
            .map_err(|_| incomplete("PostgreSQL dump cannot be read".into()))?;
        self.exec(docker, &args, TRANSFER_LIMIT, cancel, Some(input), None)
            .await
            .map_err(|failure| incomplete(failure.hidden("Docker pg_restore")))?;
        let released_epoch = database
            .release_restored_epoch(&target.database_url)
            .await?;
        let inspection = database.inspect(&target.database_url).await?;
        for (extension, present) in [
            ("pg_search", inspection.pg_search),
            ("pgaudit", inspection.pgaudit),
            ("pgcrypto", inspection.pgcrypto),
        ] {
            if !present {
                return Err(format!(
                    "PostgreSQL restore probe failed: {extension} missing"
                ));
            }
        }
        Ok(Restored {
            target: redact_database_url(&target.database_url),
            dump_sha256: prepared.dump_sha256,
            sha256_verified: prepared.sha256_verified,
            released_epoch,
            inspection,
        })
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    fn checked_home<'a>(&'a self, claim: Option<&'a HomeClaim>) -> Result<&'a Path, String> {
        match claim {
            None => Ok(&self.home),
            Some(claim) if claim.holds_home(&self.home) => Ok(claim.gobby_home()),
            Some(_) => Err("Maintenance claim does not hold this Gobby home".into()),
        }
    }

    /// Keeps every daemon and every other maintenance out until it is dropped.
    fn claim(&self) -> Result<MaintenanceAdmission, String> {
        require_maintenance_claim(&self.home.join("gobby.pid"), None).map_err(|error| {
            match error {
                MaintenanceClaimError::Busy(_) => "Stop the daemon first: gobby stop",
                MaintenanceClaimError::Unavailable => "The daemon's lock cannot be claimed",
            }
            .into()
        })
    }

    pub(crate) fn docker(&self) -> Result<Docker, String> {
        Docker::find(&self.environment).ok_or_else(|| "Docker executable is unavailable".into())
    }

    pub(crate) fn dump_limit(&self) -> Result<Duration, String> {
        let text = value(&self.environment, DUMP_LIMIT_ENV)
            .map(|text| text.to_string_lossy().trim().to_owned())
            .unwrap_or_default();
        if text.is_empty() {
            return Ok(TRANSFER_LIMIT);
        }
        match text.parse::<u32>() {
            Ok(seconds) if seconds > 0 => Ok(Duration::from_secs(seconds.into())),
            _ => Err(format!("{DUMP_LIMIT_ENV} must be a positive integer")),
        }
    }

    /// Lets `pg_restore` read the archive's list. It does not notice every cut archive.
    pub(crate) async fn check_archive(
        &self,
        docker: &Docker,
        target: &Target,
        archive: &File,
        cancel: &CancelSignal,
    ) -> Result<(), String> {
        let args = ["exec", "-i", &target.container, "pg_restore", "--list"];
        let input =
            files::rewound(archive).map_err(|_| "PostgreSQL dump cannot be read".to_owned())?;
        self.exec(docker, &args, LIST_LIMIT, cancel, Some(input), None)
            .await
            .map_err(|failure| {
                failure.shown_for_database("Docker pg_restore --list", &target.database_url)
            })
    }

    pub(crate) async fn exec(
        &self,
        docker: &Docker,
        args: &[&str],
        limit: Duration,
        cancel: &CancelSignal,
        stdin: Option<File>,
        stdout: Option<File>,
    ) -> Result<(), Failure> {
        let call = Invocation {
            context: "PostgreSQL backup",
            args: args.iter().map(OsString::from).collect(),
            directory: &self.home,
            environment: &self.environment,
            overlay: ProviderEnvironment::new(),
            limit,
            cancel,
        };
        let ended = docker
            .stream(call, stdin, stdout)
            .await
            .map_err(|error| Failure {
                reason: match error {
                    DockerError::Protected(text) => text,
                    DockerError::TimedOut => format!("timed out after {}s", limit.as_secs()),
                    DockerError::Interrupted => "interrupted".into(),
                    DockerError::Failed(cause) => cause.to_string(),
                },
                stderr: String::new(),
            })?;
        if ended.code == 0 {
            return Ok(());
        }
        Err(Failure {
            reason: format!("exit {}", ended.code),
            stderr: String::from_utf8_lossy(&ended.stderr).trim().to_owned(),
        })
    }
}

/// Why a docker command failed.
pub(crate) struct Failure {
    reason: String,
    stderr: String,
}

impl Failure {
    pub(crate) fn shown_for_database(mut self, action: &str, database_url: &str) -> String {
        self.stderr = redact_database_diagnostic(&self.stderr, database_url);
        self.shown(action)
    }

    /// With the command's own text, when it left one.
    pub(crate) fn shown(self, action: &str) -> String {
        let detail = if self.stderr.is_empty() {
            self.reason
        } else {
            self.stderr
        };
        format!("{action} failed: {detail}")
    }

    /// Without the command's own text, which can hold row values.
    fn hidden(self, action: &str) -> String {
        format!("{action} failed: {}", self.reason)
    }
}

/// The user and the database of an allowed target.
pub(crate) fn account(target: &Target) -> Result<(String, String), String> {
    let config = target.database_url.parse::<Config>().ok();
    config
        .as_ref()
        .and_then(|config| Some((config.get_user()?.into(), config.get_dbname()?.into())))
        .ok_or_else(|| "The PostgreSQL address is malformed".into())
}

fn unwritten(error: io::Error) -> String {
    format!("PostgreSQL backup cannot be written: {error}")
}
