//! Hub backup orchestration.

use std::{
    collections::BTreeMap,
    fs, io,
    io::{Read as _, Write as _},
    os::unix::ffi::OsStrExt as _,
    path::Path,
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use gobby_core::child::CancelSignal;
use rustix::fd::OwnedFd;
use serde_json::{Map, Value, json};

use super::integrity::{
    PublishError, StagingBackup, create_artifact, digest_reader, open_regular_binary,
    verify_artifacts,
};
use super::manifest::{
    ArtifactRecord, HubBackupManifest, MANIFEST_FORMAT, MANIFEST_NAME, MANIFEST_VERSION,
    STORE_KEYS, StoreRecord, VerificationState, write_manifest,
};
use super::restore::{FILES_PATH, claim, prove_target};
use super::verify::{ProofFailure, VerifyContext, verify_store};
use super::{falkordb, postgres, qdrant, volumes};
use crate::files_archive::{HomeClaim, restore::verify_archive, write::archive_files_home};
use crate::postgres_backup::{HubDatabase, PostgresBackup};

/// Local Docker images used to prove that each captured store restores.
pub struct VerificationImages<'a> {
    pub postgres: &'a str,
    pub qdrant: &'a str,
    pub falkordb: &'a str,
    pub volumes: &'a str,
}

/// Sources admitted by the one-shot caller and the requested publication path.
pub struct RunRequest<'a> {
    pub output: &'a Path,
    pub files_home: &'a Path,
    pub database_url: &'a str,
    pub postgres_container: &'a str,
    pub gobby_version: &'a str,
    pub qdrant_url: &'a str,
    pub qdrant_api_key: Option<&'a str>,
    pub qdrant_options: Option<&'a qdrant::CaptureOptions>,
    pub falkordb_container: &'a str,
    pub falkordb_save_limit: Duration,
    pub volumes: &'a [&'a str],
    pub volume_containers: &'a [&'a str],
    pub volume_service_limits: volumes::ColdServiceLimits,
    pub images: VerificationImages<'a>,
}

/// Captures cold hub state and verifies each store before publishing the manifest.
pub async fn run(
    runner: &PostgresBackup,
    request: RunRequest<'_>,
    cancel: &CancelSignal,
) -> Result<HubBackupManifest, String> {
    let claim = claim(runner.home())?;
    let runner = &PostgresBackup::new(claim.gobby_home().to_owned(), runner.environment().clone());
    let mut target = runner.target_with_claim(&claim).await?;
    if target.database_url != request.database_url {
        return Err("The hub database changed after backup preflight".into());
    }
    if request.postgres_container.len() != 64
        || !request
            .postgres_container
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || !request
            .volume_containers
            .contains(&request.postgres_container)
    {
        return Err("The PostgreSQL container was not admitted for the backup".into());
    }
    target.container = request.postgres_container.to_owned();
    let docker = runner.docker()?;
    prove_target(runner, &HubDatabase, &docker, &target, cancel).await?;
    let mut stage_owner =
        Arc::new(StagingBackup::create(request.output).map_err(publication_error)?);
    let staging = stage_owner.path();
    let environment = runner.environment();
    check_staging(&stage_owner)?;
    let mut postgres = postgres::capture(runner, &target, staging, cancel).await?;
    // Capture drains ended managed roles before dumping. Probe the same cold state.
    let source = postgres::inventory(&target.database_url).await?;
    postgres
        .details
        .insert("schema_object_counts".into(), json!(source.object_counts));
    postgres.details.insert("roles".into(), json!(source.roles));
    check_staging(&stage_owner)?;
    let (qdrant_artifacts, qdrant_details) = qdrant::capture(
        request.qdrant_url,
        request.qdrant_api_key,
        staging,
        request.qdrant_options,
        cancel,
    )
    .await
    .map_err(|error| format!("Unable to capture Qdrant: {error}"))?;
    check_staging(&stage_owner)?;
    let (falkor_artifacts, falkor_details) = falkordb::capture(
        &docker,
        environment,
        staging,
        request.falkordb_container,
        request.falkordb_save_limit,
        cancel,
    )
    .await
    .map_err(|error| format!("Unable to capture FalkorDB: {error}"))?;
    check_staging(&stage_owner)?;
    let (volume_artifacts, volume_details) = volumes::capture_cold(
        &docker,
        environment,
        staging,
        request.volumes,
        request.images.volumes,
        volumes::VolumeServices {
            home: claim.gobby_home(),
            containers: request.volume_containers,
            limits: request.volume_service_limits,
        },
        cancel,
    )
    .await
    .map_err(|error| format!("Unable to archive hub volumes: {error}"))?;

    let files_home = request.files_home.to_owned();
    let stage = Arc::clone(&stage_owner);
    let (claim, (files_artifact, files_store), ancillary) =
        tokio::task::spawn_blocking(move || {
            check_staging(&stage)?;
            let files = archive_hub_files(&claim, &files_home, &stage)?;
            check_staging(&stage)?;
            let mut ancillary =
                postgres::archive_allow_audit_logs(&claim.gobby_home().join("logs"), stage.path())?;
            check_staging(&stage)?;
            ancillary
                .extend(archive_machine_identity(&claim, stage.path()).map_err(publication_error)?);
            Ok::<_, String>((claim, files, ancillary))
        })
        .await
        .map_err(|_| "Hub files backup stopped unexpectedly")??;

    let mut manifest = HubBackupManifest {
        manifest_format: MANIFEST_FORMAT.into(),
        manifest_version: MANIFEST_VERSION,
        created_at: Utc::now().to_rfc3339(),
        gobby_version: request.gobby_version.into(),
        source_identity: source.identity,
        backup_starting_head: source.schema_head,
        row_count_probes: source.row_counts,
        artifacts: postgres.artifacts,
        stores: [
            (
                "postgres".into(),
                archived("pg_dump custom format with globals", postgres.details),
            ),
            (
                "qdrant".into(),
                archived("collection snapshots", qdrant_details),
            ),
            ("falkordb".into(), archived("FalkorDB RDB", falkor_details)),
            (
                "volumes".into(),
                archived("cold Docker volume archives", volume_details),
            ),
            ("files".into(), files_store),
        ]
        .into_iter()
        .collect(),
        epoch_id: None,
    };
    manifest.artifacts.extend(qdrant_artifacts);
    manifest.artifacts.extend(falkor_artifacts);
    manifest.artifacts.extend(volume_artifacts);
    manifest.artifacts.push(files_artifact);
    manifest.artifacts.extend(ancillary);

    let mut failures = BTreeMap::new();
    for (kind, image) in [
        ("postgres", request.images.postgres),
        ("qdrant", request.images.qdrant),
        ("falkordb", request.images.falkordb),
        ("volumes", request.images.volumes),
    ] {
        check_staging(&stage_owner)?;
        let context = VerifyContext {
            docker: &docker,
            environment,
            root: staging,
            image,
            cancel,
        };
        let proof = verify_store(&context, kind, &manifest).await;
        let store = manifest
            .stores
            .get_mut(kind)
            .ok_or("Hub backup store is missing")?;
        match proof {
            Ok((verified, details)) => {
                store.restore_verified = verified;
                store.details.extend(details);
            }
            Err(error) => {
                let failure = ProofFailure::from_error(&error);
                store
                    .details
                    .insert("verification_error".into(), json!(error.kind().to_string()));
                store
                    .details
                    .insert("verification_failure".into(), json!(failure.to_string()));
                failures.insert(kind, failure);
            }
        }
        if cancel.is_cancelled() {
            return Err("Hub backup was interrupted before publication".into());
        }
    }
    if cancel.is_cancelled() {
        return Err("Hub backup was interrupted before publication".into());
    }
    let stage = Arc::get_mut(&mut stage_owner).ok_or("Hub backup staging is still in use")?;
    finish_staging(
        &claim,
        stage,
        request.output,
        &manifest,
        &failures,
        sync_parent_directory,
    )?;
    Ok(manifest)
}

fn archived(method: &str, details: Map<String, Value>) -> StoreRecord {
    StoreRecord {
        archive_verified: verified(method),
        restore_verified: VerificationState {
            verified: false,
            method: None,
            timestamp: None,
        },
        details,
    }
}

fn verified(method: &str) -> VerificationState {
    VerificationState {
        verified: true,
        method: Some(method.into()),
        timestamp: Some(Utc::now().to_rfc3339()),
    }
}

fn archive_hub_files(
    claim: &HomeClaim,
    files_home: &Path,
    stage: &StagingBackup,
) -> Result<(ArtifactRecord, StoreRecord), String> {
    fs::create_dir(stage.path().join("files")).map_err(publication_error)?;
    let path = stage.path().join(FILES_PATH);
    let summary = archive_files_home(files_home, claim.gobby_home(), &path)
        .map_err(|error| error.to_string())?;
    let mut store = archived(
        "cold files_home tar",
        Map::from_iter([("members".into(), json!(summary.members))]),
    );
    check_staging(stage)?;
    if open_regular_binary(&path)
        .ok()
        .and_then(|archive| verify_archive(archive, &summary.sha256).ok())
        == Some(summary.members)
    {
        store.restore_verified = verified("safe files_home archive inventory");
    } else {
        store.details.insert(
            "verification_error".into(),
            json!("files archive verification failed"),
        );
    }
    Ok((
        ArtifactRecord {
            name: "files_home".into(),
            path: FILES_PATH.into(),
            sha256: summary.sha256,
            size_bytes: summary.size_bytes,
        },
        store,
    ))
}

fn archive_machine_identity(claim: &HomeClaim, stage: &Path) -> io::Result<Option<ArtifactRecord>> {
    use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags};
    use rustix::io::Errno;

    const LIMIT: u64 = 4096;
    const PATH: &str = "identity/machine_id";
    match fs::statat(claim.directory(), "machine_id", AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    // Match the durable-file writer's owner-only sidecar lock.
    let lock = fs::openat(
        claim.directory(),
        ".machine_id.lock",
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let stat = fs::fstat(&lock)?;
    if fs::FileType::from_raw_mode(stat.st_mode) != fs::FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted machine identity lock",
        ));
    }
    fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let mut content = Vec::new();
    open_regular_binary(&claim.gobby_home().join("machine_id"))?
        .take(LIMIT + 1)
        .read_to_end(&mut content)?;
    if content.len() as u64 > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "machine identity is too large",
        ));
    }
    let (sha256, size_bytes) = digest_reader(content.as_slice())?;
    let mut file = create_artifact(stage, PATH)?;
    file.write_all(&content)?;
    file.sync_all()?;
    Ok(Some(ArtifactRecord {
        name: "machine_identity".into(),
        path: PATH.into(),
        sha256,
        size_bytes,
    }))
}

/// Writes the checksummed manifest and publishes the whole archive under the held claim.
pub fn finish_backup(
    claim: &HomeClaim,
    stage: &Path,
    output: &Path,
    manifest: &HubBackupManifest,
) -> Result<(), String> {
    finish_backup_with_parent_sync(claim, stage, output, manifest, sync_parent_directory)
}

fn sync_parent_directory(parent: &OwnedFd) -> io::Result<()> {
    rustix::fs::fsync(parent).map_err(io::Error::from)
}

fn finish_backup_with_parent_sync(
    claim: &HomeClaim,
    stage: &Path,
    output: &Path,
    manifest: &HubBackupManifest,
    sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> Result<(), String> {
    let mut stage = StagingBackup::open(stage).map_err(publication_error)?;
    finish_staging(
        claim,
        &mut stage,
        output,
        manifest,
        &BTreeMap::new(),
        sync_parent,
    )
}

fn finish_staging(
    claim: &HomeClaim,
    stage: &mut StagingBackup,
    output: &Path,
    manifest: &HubBackupManifest,
    failures: &BTreeMap<&str, ProofFailure>,
    sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> Result<(), String> {
    if !claim.holds_home(claim.gobby_home()) {
        return Err("Maintenance claim does not hold this Gobby home".into());
    }
    check_staging(stage)?;
    let failed_stores: Vec<_> = STORE_KEYS
        .into_iter()
        .filter(|name| {
            manifest.stores.get(*name).is_none_or(|store| {
                !store.archive_verified.verified || !store.restore_verified.verified
            })
        })
        .collect();
    let failure = if let Some(first) = failed_stores.first() {
        let message = failed_stores
            .iter()
            .map(|store| match failures.get(store) {
                Some(failure) => format!("{store} verification failed {failure}"),
                None => format!("{store} verification failed at proof (unverified)"),
            })
            .collect::<Vec<_>>()
            .join("; ");
        Some((*first, message))
    } else {
        verify_artifacts(stage.path(), &manifest.artifacts)
            .err()
            .map(|error| {
                (
                    "artifacts",
                    format!("artifacts verification failed: {error}"),
                )
            })
    };
    check_staging(stage)?;
    if let Some((check, message)) = failure {
        stage.retain();
        return Err(retain_unverified(
            stage,
            output,
            manifest,
            check,
            message,
            sync_parent,
        ));
    }
    write_manifest(manifest, &stage.path().join(MANIFEST_NAME)).map_err(publication_error)?;
    match stage.publish(output, sync_parent) {
        Ok(()) => Ok(()),
        Err(PublishError::PublishedParentSyncFailed { source, retained }) => {
            match retained.reverify(output, manifest) {
                Ok(()) => Err(format!(
                    "Backup retained and reverified after parent sync failed: {source}"
                )),
                Err(_) => Err(format!(
                    "Backup retained but could not reverify it after parent sync failed: {source}"
                )),
            }
        }
        Err(error) => Err(format!(
            "Backup staging {}: {error}",
            stage.path().display()
        )),
    }
}

fn check_staging(stage: &StagingBackup) -> Result<(), String> {
    stage
        .check_path()
        .map_err(|error| format!("Backup staging {}: {error}", stage.path().display()))
}

fn retain_unverified(
    stage: &StagingBackup,
    output: &Path,
    manifest: &HubBackupManifest,
    check: &str,
    mut message: String,
    sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> String {
    use std::ffi::{OsStr, OsString};

    if let Err(error) = write_manifest(manifest, &stage.path().join("manifest.unverified.json")) {
        message.push_str(&format!(
            ". Could not write the unverified backup manifest: {error}"
        ));
    }
    let output_name = output.file_name().unwrap_or_default();
    let stage_name = stage.path().file_name().unwrap_or_default().as_bytes();
    let mut prefix = OsString::from(".");
    prefix.push(output_name);
    prefix.push(".");
    let suffix = stage_name
        .strip_prefix(prefix.as_bytes())
        .unwrap_or(stage_name);
    let suffix = suffix.strip_suffix(b".tmp").unwrap_or(suffix);
    let mut name = output_name.to_owned();
    name.push(format!(".unverified-{check}-"));
    name.push(OsStr::from_bytes(suffix));
    let quarantine = output.with_file_name(name);
    let retained = match stage.publish(&quarantine, sync_parent) {
        Ok(()) => quarantine.as_path(),
        Err(error @ PublishError::PublishedParentSyncFailed { .. }) => {
            message.push_str(&format!(
                ". Could not sync the unverified backup parent: {error}"
            ));
            quarantine.as_path()
        }
        Err(error) => {
            message.push_str(&format!(
                ". Could not rename the unverified backup: {error}"
            ));
            if let Err(identity_error) = check_staging(stage) {
                return format!("{message}. {identity_error}");
            }
            stage.path()
        }
    };
    format!(
        "{message}. Unverified backup retained at {}",
        retained.display()
    )
}

fn publication_error(error: io::Error) -> String {
    format!("Hub backup could not be written: {error}")
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod tests {
    #[test]
    fn failed_or_dropped_capture_removes_its_staging() -> Result<(), Box<dyn std::error::Error>> {
        use super::StagingBackup;

        fn fail_capture(_stage: StagingBackup) -> std::io::Result<()> {
            Err(std::io::Error::other("fixture capture failure"))
        }

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let output = root.join("backup");
        let stage = StagingBackup::create(&output)?;
        let path = stage.path().to_owned();
        std::fs::write(path.join("database.dump"), b"fixture database")?;
        assert!(fail_capture(stage).is_err());
        assert!(!path.exists());

        let stage = StagingBackup::create(&output)?;
        let path = stage.path().to_owned();
        std::fs::write(path.join("database.dump"), b"fixture database")?;
        drop(async move {
            let _owned_stage = stage;
            std::future::pending::<()>().await;
        });
        assert!(!path.exists());
        assert!(!output.exists());
        Ok(())
    }

    use std::{
        collections::BTreeMap,
        fs,
        io::{self, Write},
        os::unix::fs::PermissionsExt,
        path::Path,
    };

    use chrono::Utc;
    use gobby_core::pid_file::{Role, claim_pid_file};

    use super::finish_backup_with_parent_sync;
    use crate::files_archive::maintenance_claim;
    use crate::hub_backup::{
        integrity::{
            create_staging_directory, file_digest, open_exclusive_binary, verify_artifacts,
        },
        manifest::{
            ArtifactRecord, HubBackupManifest, MANIFEST_FORMAT, MANIFEST_NAME, MANIFEST_VERSION,
            STORE_KEYS, SourceIdentity, StoreRecord, VerificationState, load_manifest,
        },
    };

    fn fixture(stage: &Path) -> io::Result<HubBackupManifest> {
        let artifact = stage.join("bytes");
        open_exclusive_binary(&artifact)?.write_all(b"archive bytes")?;
        let (sha256, size_bytes) = file_digest(&artifact)?;
        let created_at = Utc::now().to_rfc3339();
        let verified = VerificationState {
            verified: true,
            method: Some("fixture".into()),
            timestamp: Some(created_at.clone()),
        };
        Ok(HubBackupManifest {
            manifest_format: MANIFEST_FORMAT.into(),
            manifest_version: MANIFEST_VERSION,
            created_at,
            gobby_version: "0.9.0".into(),
            source_identity: SourceIdentity {
                pg_system_identifier: "123456789".into(),
                database_name: "gobby_test".into(),
                database_oid: 16_384,
            },
            backup_starting_head: 1,
            row_count_probes: Default::default(),
            artifacts: vec![ArtifactRecord {
                name: "bytes".into(),
                path: "bytes".into(),
                sha256,
                size_bytes,
            }],
            stores: STORE_KEYS
                .into_iter()
                .map(|store| {
                    (
                        store.into(),
                        StoreRecord {
                            archive_verified: verified.clone(),
                            restore_verified: verified.clone(),
                            details: Default::default(),
                        },
                    )
                })
                .collect(),
            epoch_id: None,
        })
    }

    #[test]
    fn a_replaced_staging_directory_cannot_be_published() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::{StagingBackup, create_artifact, finish_staging, sync_parent_directory};

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        fs::create_dir(&home)?;
        let claim = maintenance_claim(&home)?;
        let parent = root.join("shared");
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o770))?;
        let output = parent.join("backup");
        let mut stage = StagingBackup::create(&output)?;
        let original_path = stage.path().to_owned();
        let manifest = fixture(&original_path)?;
        create_artifact(&original_path, "postgres/extra")?.write_all(b"original")?;

        let moved = parent.join("moved");
        fs::rename(&original_path, &moved)?;
        fs::create_dir(&original_path)?;
        fs::set_permissions(&original_path, fs::Permissions::from_mode(0o700))?;
        fixture(&original_path)?;

        let error = finish_staging(
            &claim,
            &mut stage,
            &output,
            &manifest,
            &BTreeMap::new(),
            sync_parent_directory,
        )
        .expect_err("staging identity changed");
        assert!(error.contains("backup staging changed"), "{error}");
        assert!(error.contains(&*original_path.to_string_lossy()), "{error}");
        drop(stage);

        assert_eq!(fs::read(moved.join("postgres/extra"))?, b"original");
        assert_eq!(fs::read_dir(&original_path)?.count(), 1);
        assert_eq!(fs::read_dir(&parent)?.count(), 2);
        Ok(())
    }

    #[test]
    fn no_daemon_starts_during_a_backup() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        fs::create_dir(&home)?;
        let pid = home.join("gobby.pid");
        let claim = maintenance_claim(&home)?;
        let output = root.join("backup");
        let stage = create_staging_directory(&output)?;
        let manifest = fixture(&stage)?;
        finish_backup_with_parent_sync(&claim, &stage, &output, &manifest, |parent| {
            assert!(output.join(MANIFEST_NAME).is_file());
            assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
            rustix::fs::fsync(parent).map_err(io::Error::from)
        })?;
        drop(claim);
        assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
        Ok(())
    }

    #[test]
    fn publication_reports_all_failed_stores_without_exposing_metadata()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        fs::create_dir(&home)?;
        let claim = maintenance_claim(&home)?;
        let output = root.join("backup");
        let stage = create_staging_directory(&output)?;
        let mut manifest = fixture(&stage)?;
        let volumes = manifest.stores.get_mut("volumes").unwrap();
        volumes.archive_verified.verified = false;
        let qdrant = manifest.stores.get_mut("qdrant").unwrap();
        qdrant.restore_verified.verified = false;
        qdrant.details.insert(
            "verification_error".into(),
            serde_json::json!("fixture raw stderr with sensitive collection metadata"),
        );

        let error = super::finish_backup(&claim, &stage, &output, &manifest)
            .expect_err("failed stores must prevent publication");
        let (failures, retained) = error
            .split_once(". Unverified backup retained at ")
            .expect("the failure must name the retained backup");
        assert_eq!(
            failures,
            "qdrant verification failed at proof (unverified); volumes verification failed at proof (unverified)"
        );
        assert!(
            Path::new(retained)
                .join("manifest.unverified.json")
                .is_file()
        );
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn publication_displays_the_verifier_stage_and_numeric_exit_code()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{ProofFailure, StagingBackup, finish_staging, sync_parent_directory};
        use crate::hub_backup::verify::ProofStage;

        for (stage, code, expected) in [
            (
                ProofStage::Readiness,
                42,
                "qdrant verification failed at readiness (exit 42)",
            ),
            (
                ProofStage::Start,
                127,
                "qdrant verification failed at start (exit 127)",
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let home = root.join("home");
            fs::create_dir(&home)?;
            let claim = maintenance_claim(&home)?;
            let output = root.join("backup");
            let mut backup = StagingBackup::create(&output)?;
            let mut manifest = fixture(backup.path())?;
            manifest
                .stores
                .get_mut("qdrant")
                .unwrap()
                .restore_verified
                .verified = false;
            let error = ProofFailure::exit(stage, code, "fixture internal raw process text");
            let failures = BTreeMap::from([("qdrant", ProofFailure::from_error(&error))]);
            let error = finish_staging(
                &claim,
                &mut backup,
                &output,
                &manifest,
                &failures,
                sync_parent_directory,
            )
            .expect_err("a stopped verifier must prevent publication");
            let (message, retained) = error
                .split_once(". Unverified backup retained at ")
                .expect("the failure must name the retained backup");
            assert_eq!(message, expected);
            assert!(Path::new(retained).is_dir());
        }
        Ok(())
    }

    #[test]
    fn a_failed_parent_sync_keeps_the_backup() -> Result<(), Box<dyn std::error::Error>> {
        for damaged in [None, Some("manifest"), Some("artifact"), Some("parent")] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let home = root.join("home");
            fs::create_dir(&home)?;
            let claim = maintenance_claim(&home)?;
            let output = root.join("backup");
            let stage = create_staging_directory(&output)?;
            let manifest = fixture(&stage)?;
            let error = finish_backup_with_parent_sync(&claim, &stage, &output, &manifest, |_| {
                assert!(!stage.exists());
                assert!(output.is_dir());
                match damaged {
                    Some("manifest") => fs::write(output.join(MANIFEST_NAME), b"incomplete")?,
                    Some("artifact") => fs::write(output.join("bytes"), b"changed bytes")?,
                    Some("parent") => {
                        fs::set_permissions(&root, fs::Permissions::from_mode(0o770))?
                    }
                    _ => {}
                }
                Err(io::Error::other("fixture parent sync failure"))
            })
            .expect_err("a parent sync error cannot report a successful publication")
            .to_string();
            assert!(error.contains("parent sync"), "{error}");
            assert_eq!(
                error.contains("could not reverify"),
                matches!(damaged, Some("manifest" | "artifact")),
                "{error}"
            );
            assert!(output.is_dir());
            if matches!(damaged, None | Some("parent")) {
                let kept = load_manifest(&output.join(MANIFEST_NAME))?;
                assert_eq!(kept, manifest);
                verify_artifacts(&output, &kept.artifacts)?;
            }
        }
        Ok(())
    }
}
