//! One whole hub backup run.

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn an_unverified_backup_is_marked() -> Result<(), Box<dyn std::error::Error>> {
    use std::fs;

    use chrono::Utc;
    use gobby_maintenance::{
        files_archive::maintenance_claim,
        hub_backup::{
            integrity::{create_staging_directory, verify_artifacts},
            manifest::{MANIFEST_NAME, VerificationState, load_manifest},
            run::finish_backup,
        },
    };

    use super::hub_backup_restore::fixture_manifest;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let home = root.join("home");
    fs::create_dir(&home)?;
    let claim = maintenance_claim(&home)?;
    let output = root.join("backup");
    let stage = create_staging_directory(&output)?;
    let mut manifest = fixture_manifest(&stage, Utc::now())?;
    manifest
        .stores
        .get_mut("qdrant")
        .expect("fixture qdrant store")
        .restore_verified = VerificationState {
        verified: false,
        method: None,
        timestamp: None,
    };

    assert!(finish_backup(&claim, &stage, &output, &manifest).is_err());
    assert!(!stage.exists(), "keep the backup at its published name");
    let kept = load_manifest(&output.join(MANIFEST_NAME))?;
    verify_artifacts(&output, &kept.artifacts)?;
    assert!(!kept.stores["qdrant"].restore_verified.verified);
    assert!(kept.stores["files"].restore_verified.verified);
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn publishing_needs_trusted_parents() -> std::io::Result<()> {
    use std::{fs, io::Write, os::unix::fs::PermissionsExt};

    use gobby_maintenance::hub_backup::integrity::{
        create_staging_directory, open_exclusive_binary, publish_staged_backup,
    };

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let mut published_under_untrusted_directory = Vec::new();
    for untrusted in ["parent", "staging"] {
        let parent = root.join(untrusted);
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        let output = parent.join("backup");
        let staging = create_staging_directory(&output)?;
        open_exclusive_binary(&staging.join("probe"))?.write_all(b"probe")?;
        let directory = if untrusted == "parent" {
            &parent
        } else {
            &staging
        };
        fs::set_permissions(directory, fs::Permissions::from_mode(0o770))?;
        let result = publish_staged_backup(&staging, &output);
        if result.is_ok() || output.exists() || !staging.join("probe").is_file() {
            published_under_untrusted_directory.push(untrusted);
        }
    }
    assert_eq!(
        published_under_untrusted_directory,
        Vec::<&str>::new(),
        "publication must refuse group-writable parent and staging directories before rename"
    );
    let untrusted_parent = root.join("parent");
    let entries = fs::read_dir(&untrusted_parent)?.count();
    assert!(
        create_staging_directory(&untrusted_parent.join("another-backup")).is_err(),
        "backup must refuse the untrusted parent before staging"
    );
    assert_eq!(fs::read_dir(&untrusted_parent)?.count(), entries);
    Ok(())
}
