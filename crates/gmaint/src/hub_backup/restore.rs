//! Hub backup restoration.

use std::fs::File;
use std::future::Future;
use std::io::{Read as _, Seek as _};
use std::path::Path;
use std::time::Duration;

use gobby_core::child::CancelSignal;
use rustix::fs::{Mode, OFlags, openat};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

use super::globals;
use super::integrity::{digest_reader, open_regular_binary, verify_artifacts};
use super::manifest::{ArtifactRecord, MANIFEST_NAME, load_manifest};
use super::postgres::{DUMP_PATH, GLOBALS_PATH, drain_restored_principals};
use crate::files_archive::{HomeClaim, maintenance_claim, restore as files_archive};
use crate::postgres_backup::hub::{CONNECT_LIMIT, connect, parse};
use crate::postgres_backup::target::Target;
use crate::postgres_backup::{Database, HubDatabase, PostgresBackup, RestoreDigest, account};
use crate::services::docker_guard::Docker;

pub(super) const FILES_PATH: &str = "files/files_home.tar";
const IDENTIFY: &str = "SELECT system_identifier::text FROM pg_control_system()";
const IDENTITY_LIMIT: Duration = Duration::from_secs(30);
const PID_LIMIT: u64 = 64;

/// The database connection used to check and prepare a restored hub.
pub trait RestoreDatabase: Database {
    fn system_identifier(
        &self,
        database_url: &str,
    ) -> impl Future<Output = Result<String, String>> + Send;

    fn drain_restored_principals(
        &self,
        database_url: &str,
    ) -> impl Future<Output = Result<i64, String>> + Send;
}

impl RestoreDatabase for HubDatabase {
    async fn system_identifier(&self, database_url: &str) -> Result<String, String> {
        const FAILED: &str = "Unable to prove the destination PostgreSQL system identifier";
        let client = connect(&parse(database_url)?, CONNECT_LIMIT)
            .await
            .map_err(|_| FAILED)?;
        let row = tokio::time::timeout(IDENTITY_LIMIT, client.query_one(IDENTIFY, &[]))
            .await
            .map_err(|_| FAILED)?
            .map_err(|_| FAILED)?;
        row.try_get(0).map_err(|_| FAILED.into())
    }

    async fn drain_restored_principals(&self, database_url: &str) -> Result<i64, String> {
        drain_restored_principals(database_url).await
    }
}

/// The explicit restore destination and its three-artifact backup.
pub struct RestoreRequest<'a> {
    pub backup: &'a Path,
    pub files_home: &'a Path,
    pub database_url: &'a str,
    pub clean: bool,
}

/// The outcome of a verified restore and its principal drain.
#[derive(Debug)]
pub struct RestoreReport {
    pub released_epoch: Option<uuid::Uuid>,
    pub drained_principals: i64,
}

/// Proves daemon absence while holding the maintenance lock for the resolved home.
pub fn claim(home: &Path) -> Result<HomeClaim, String> {
    let claim = maintenance_claim(home).map_err(|error| error.to_string())?;
    const MALFORMED: &str = "Cannot prove daemon absence: invalid gobby.pid record";
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let pid_file = match openat(claim.directory(), "gobby.pid", flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(claim),
        Err(_) => return Err(MALFORMED.into()),
    };
    if !pid_file.metadata().map_err(|_| MALFORMED)?.is_file() {
        return Err(MALFORMED.into());
    }
    let mut text = String::new();
    let size = pid_file
        .take(PID_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|_| MALFORMED)?;
    if size as u64 > PID_LIMIT {
        return Err(MALFORMED.into());
    }
    let pid = text
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 0)
        .and_then(Pid::from_raw)
        .ok_or(MALFORMED)?;
    match test_kill_process(pid) {
        Err(Errno::SRCH) => Ok(claim),
        Ok(()) | Err(Errno::PERM) => Err("Stop the daemon first: gobby stop".into()),
        Err(_) => Err("Cannot prove daemon absence: unable to check gobby.pid".into()),
    }
}

struct RestoreInputs {
    files: File,
    files_sha256: String,
    globals: globals::PreparedGlobals,
    dump: ArtifactRecord,
}

fn required(records: &[ArtifactRecord], path: &str) -> Result<ArtifactRecord, String> {
    let mut matching = records.iter().filter(|record| record.path == path);
    match (matching.next(), matching.next()) {
        (Some(record), None) => Ok(record.clone()),
        _ => Err(format!(
            "Hub backup must list exactly one artifact for {path}"
        )),
    }
}

fn inputs(backup: &Path) -> Result<RestoreInputs, String> {
    let manifest =
        load_manifest(&backup.join(MANIFEST_NAME)).map_err(|_| "Invalid hub backup manifest")?;
    let files_record = required(&manifest.artifacts, FILES_PATH)?;
    let globals = required(&manifest.artifacts, GLOBALS_PATH)?;
    let dump = required(&manifest.artifacts, DUMP_PATH)?;
    let postgres = &manifest.stores["postgres"];
    if !postgres.archive_verified.verified || !postgres.restore_verified.verified {
        return Err("Hub backup has no verified PostgreSQL restore artifact".into());
    }
    let mut extras = manifest.artifacts;
    extras.retain(|record| record.path != FILES_PATH && record.path != DUMP_PATH);
    verify_artifacts(backup, &extras).map_err(|_| "Hub backup artifact verification failed")?;

    let mut files = open_regular_binary(&backup.join(FILES_PATH))
        .map_err(|_| "Hub files archive cannot be opened")?;
    let (sha256, size) =
        digest_reader(&mut files).map_err(|_| "Hub files archive cannot be read")?;
    if sha256 != files_record.sha256 || size != files_record.size_bytes {
        return Err("Hub files archive does not match its manifest".into());
    }
    files
        .rewind()
        .map_err(|_| "Hub files archive cannot be read")?;
    let globals = globals::prepare(&backup.join(GLOBALS_PATH), &globals.sha256)?;
    Ok(RestoreInputs {
        files,
        files_sha256: sha256,
        globals,
        dump,
    })
}

pub(super) async fn prove_target(
    runner: &PostgresBackup,
    database: &impl RestoreDatabase,
    docker: &Docker,
    target: &Target,
    cancel: &CancelSignal,
) -> Result<(), String> {
    const UNPROVED: &str = "Unable to prove the destination PostgreSQL system identifier";
    let (user, _) = account(target)?;
    let args = [
        "exec",
        &target.container,
        "psql",
        "-X",
        "-U",
        &user,
        "-d",
        "postgres",
        "-At",
        "-v",
        "ON_ERROR_STOP=1",
        "-c",
        IDENTIFY,
    ];
    let mut output = tempfile::tempfile().map_err(|_| UNPROVED)?;
    let writer = output.try_clone().map_err(|_| UNPROVED)?;
    runner
        .exec(docker, &args, IDENTITY_LIMIT, cancel, None, Some(writer))
        .await
        .map_err(|_| UNPROVED)?;
    output.rewind().map_err(|_| UNPROVED)?;
    let mut text = String::new();
    if output
        .take(65)
        .read_to_string(&mut text)
        .map_err(|_| UNPROVED)?
        > 64
    {
        return Err(UNPROVED.into());
    }
    let expected = text.trim().parse::<u64>().map_err(|_| UNPROVED)?;
    let actual = database
        .system_identifier(&target.database_url)
        .await?
        .parse::<u64>()
        .map_err(|_| UNPROVED)?;
    if expected == 0 || actual != expected {
        return Err("The destination address reaches a different PostgreSQL system".into());
    }
    Ok(())
}

/// Restores verified files, globals and the PostgreSQL archive under one home claim.
pub async fn restore(
    runner: &PostgresBackup,
    database: &impl RestoreDatabase,
    request: RestoreRequest<'_>,
    cancel: &CancelSignal,
) -> Result<RestoreReport, String> {
    let claim = claim(runner.home())?;
    let runner = &PostgresBackup::new(claim.gobby_home().to_owned(), runner.environment().clone());
    let backup = request.backup.to_owned();
    let RestoreInputs {
        files,
        files_sha256,
        globals,
        dump,
    } = tokio::task::spawn_blocking(move || inputs(&backup))
        .await
        .map_err(|_| "Unable to validate hub backup artifacts")??;
    let target = runner.explicit_target(&claim, request.database_url).await?;
    let docker = runner.docker()?;
    prove_target(runner, database, &docker, &target, cancel).await?;
    let prepared = runner
        .prepare_restore(
            claim.gobby_home(),
            &target,
            &docker,
            &request.backup.join(DUMP_PATH),
            RestoreDigest::Manifest {
                sha256: dump.sha256,
                size_bytes: dump.size_bytes,
            },
            cancel,
        )
        .await?;
    if cancel.is_cancelled() {
        return Err("Hub backup restore was interrupted before any change".into());
    }
    let files_home = request.files_home.to_owned();
    let claim = tokio::task::spawn_blocking(move || {
        files_archive::restore_files_home(
            files,
            &files_home,
            files_archive::RestoreOptions {
                prefix: "",
                expected_sha256: Some(&files_sha256),
            },
            &claim,
        )?;
        Ok::<_, crate::files_archive::FilesArchiveError>(claim)
    })
    .await
    .map_err(|_| "Hub files restore stopped unexpectedly")?
    .map_err(|error| error.to_string())?;
    const FILES: &str = "files_home restored";
    const GLOBALS: &str = "files_home restored, globals replayed";
    globals::apply(runner, &target, globals, cancel)
        .await
        .map_err(|error| incomplete(FILES, error))?;
    if cancel.is_cancelled() {
        return Err(incomplete(GLOBALS, "Restore was interrupted"));
    }
    let restored = runner
        .apply_restore(database, &target, &docker, prepared, request.clean, cancel)
        .await
        .map_err(|error| incomplete(GLOBALS, error))?;
    let drained_principals = database
        .drain_restored_principals(&target.database_url)
        .await
        .map_err(|error| {
            incomplete(
                "files_home restored, globals replayed, dump restored",
                error,
            )
        })?;
    drop(claim);
    Ok(RestoreReport {
        released_epoch: restored.released_epoch,
        drained_principals,
    })
}

fn incomplete(completed: &str, error: impl std::fmt::Display) -> String {
    format!(
        "{error}. Completed steps: {completed}. After resolving the error, run the restore again."
    )
}
