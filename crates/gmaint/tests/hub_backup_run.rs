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
    assert!(
        !output.exists(),
        "a failed store proof must not publish the requested name"
    );
    assert!(!stage.exists(), "move staging into quarantine");
    let kept_root = quarantine_path(&stage, &output, "qdrant")?;
    assert!(!kept_root.join(MANIFEST_NAME).exists());
    let kept = load_manifest(&kept_root.join("manifest.unverified.json"))?;
    verify_artifacts(&kept_root, &kept.artifacts)?;
    assert!(!kept.stores["qdrant"].restore_verified.verified);
    assert!(kept.stores["files"].restore_verified.verified);
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn quarantine_path(
    stage: &std::path::Path,
    output: &std::path::Path,
    check: &str,
) -> std::io::Result<std::path::PathBuf> {
    let name = output.file_name().and_then(|name| name.to_str());
    let stage_name = stage.file_name().and_then(|name| name.to_str());
    let suffix = name.zip(stage_name).and_then(|(name, stage)| {
        stage
            .strip_prefix(&format!(".{name}."))?
            .strip_suffix(".tmp")
    });
    match (name, suffix) {
        (Some(name), Some(suffix)) => {
            Ok(output.with_file_name(format!("{name}.unverified-{check}-{suffix}")))
        }
        _ => Err(std::io::Error::other("unexpected fixture staging name")),
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn an_artifact_digest_failure_is_quarantined() -> Result<(), Box<dyn std::error::Error>> {
    use std::fs;

    use chrono::Utc;
    use gobby_maintenance::{
        files_archive::maintenance_claim,
        hub_backup::{
            integrity::{create_staging_directory, verify_artifacts},
            manifest::{MANIFEST_NAME, load_manifest},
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
    let manifest = fixture_manifest(&stage, Utc::now())?;
    let damaged = &manifest
        .artifacts
        .first()
        .ok_or("missing fixture artifact")?
        .path;
    fs::write(stage.join(damaged), b"damaged fixture artifact")?;
    assert!(finish_backup(&claim, &stage, &output, &manifest).is_err());
    assert!(
        !output.exists(),
        "an artifact mismatch must not publish the requested name"
    );
    assert!(!stage.exists(), "move staging into quarantine");
    let kept_root = quarantine_path(&stage, &output, "artifacts")?;
    assert!(!kept_root.join(MANIFEST_NAME).exists());
    let kept = load_manifest(&kept_root.join("manifest.unverified.json"))?;
    assert_eq!(kept, manifest);
    assert_eq!(
        fs::read(kept_root.join(damaged))?,
        b"damaged fixture artifact"
    );
    assert!(verify_artifacts(&kept_root, &kept.artifacts).is_err());
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn publishing_accepts_a_group_writable_parent() -> std::io::Result<()> {
    use std::{fs, io::Write, os::unix::fs::PermissionsExt};

    use gobby_maintenance::hub_backup::integrity::{
        create_staging_directory, open_exclusive_binary, publish_staged_backup,
    };

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let parent = root.join("parent");
    fs::create_dir(&parent)?;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o770))?;
    let private = parent.join("private");
    fs::create_dir(&private)?;
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700))?;
    for directory in [&parent, &private] {
        let output = directory.join("backup");
        let staging = create_staging_directory(&output)?;
        open_exclusive_binary(&staging.join("probe"))?.write_all(b"probe")?;
        publish_staged_backup(&staging, &output).map_err(std::io::Error::other)?;
        assert!(!staging.exists());
        assert_eq!(fs::read(output.join("probe"))?, b"probe");
        assert_eq!(fs::metadata(&output)?.permissions().mode() & 0o777, 0o700);
    }
    assert_eq!(fs::metadata(&parent)?.permissions().mode() & 0o777, 0o770);
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn publishing_still_refuses_group_writable_staging() -> std::io::Result<()> {
    use std::{fs, io::Write, os::unix::fs::PermissionsExt};

    use gobby_maintenance::hub_backup::integrity::{
        create_staging_directory, open_exclusive_binary, publish_staged_backup,
    };

    let temp = tempfile::tempdir()?;
    let output = temp.path().canonicalize()?.join("backup");
    let staging = create_staging_directory(&output)?;
    open_exclusive_binary(&staging.join("probe"))?.write_all(b"probe")?;
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o770))?;
    assert!(publish_staged_backup(&staging, &output).is_err());
    assert!(!output.exists());
    assert_eq!(fs::read(staging.join("probe"))?, b"probe");
    Ok(())
}
