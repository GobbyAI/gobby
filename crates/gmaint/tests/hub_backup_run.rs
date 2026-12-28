//! One whole hub backup run.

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
