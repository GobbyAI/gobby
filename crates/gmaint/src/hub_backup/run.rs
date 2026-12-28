//! Hub backup orchestration.

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod tests {
    use std::{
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
                damaged.is_some(),
                "{error}"
            );
            assert!(output.is_dir());
            if damaged.is_none() {
                let kept = load_manifest(&output.join(MANIFEST_NAME))?;
                assert_eq!(kept, manifest);
                verify_artifacts(&output, &kept.artifacts)?;
            }
        }
        Ok(())
    }
}
