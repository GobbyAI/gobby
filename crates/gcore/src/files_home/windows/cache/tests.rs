use std::fs;
use std::io::{Read as _, Write as _};

use super::*;
use crate::durable_file::{FileLock, try_exclusive_lock};
use crate::windows_security::test_fixtures::{assert_owner_only, dir_with_dacl, user_sid};

#[test]
fn existing_cache_acl_admission() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let sid = user_sid();
    dir_with_dacl(
        "existing cache ACL",
        &home.path().join("cache"),
        &format!(
            "O:{sid}D:P(D;;GW;;;AN)(A;CIIO;GW;;;WD)(A;;GA;;;{sid})(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;WD)"
        ),
    );
    dir_with_dacl(
        "untrusted cache ACL",
        &home.path().join("untrusted"),
        &format!("O:{sid}D:P(A;;GA;;;{sid})(A;;GW;;;WD)"),
    );
    let home = WindowsCacheDir::hold_home(home.path())?;
    let cache = home.open_child(OsStr::new("cache"))?;
    assert_eq!(
        home.open_child(OsStr::new("untrusted")).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    let created = cache.open_or_create_child(OsStr::new("created"))?;
    assert_owner_only(created.path());
    Ok(())
}

#[test]
fn publish_uses_exclusive_stage_identity() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let cache = WindowsCacheDir::hold_home(home.path())?;
    let mut stage = cache.begin_stage(OsStr::new("stage"))?;
    let identity = stage.root().root_identity();
    let payload = [OsString::from("payload")];
    {
        let mut file = stage.create_file(&payload)?;
        file.write_all(b"whole")?;
        file.sync_all()?;
    }
    stage.sync()?;

    let published = stage.publish_into(OsStr::new("winner"))?;
    assert_eq!(published.root_identity(), identity);
    let mut bytes = Vec::new();
    published.open_file(&payload[0])?.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"whole");
    assert!(
        cache
            .path()
            .join("stage")
            .try_exists()
            .is_ok_and(|exists| !exists)
    );
    let loser = cache.begin_stage(OsStr::new("loser"))?;
    assert_eq!(
        loser.publish_into(OsStr::new("winner")).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(
        cache.open_child(OsStr::new("winner"))?.root_identity(),
        identity
    );
    Ok(())
}

#[test]
fn publish_refuses_unavailable_or_mismatched_destination_identity() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let cache = WindowsCacheDir::hold_home(home.path())?;
    let unrelated = cache.open_or_create_child(OsStr::new("unrelated"))?;
    for (name, unavailable) in [("unavailable", true), ("mismatch", false)] {
        let stage = cache.begin_stage(OsStr::new("stage"))?;
        let identity = stage.root().root_identity();
        stage.sync()?;
        let result =
            stage.publish_checked(OsStr::new(name), WindowsCacheDir::sync, |observed, _| {
                assert_eq!(identity, observed);
                if unavailable {
                    return Err(ErrorKind::Unsupported.into());
                }
                require_identity(observed, unrelated.root_identity())
            });
        assert_eq!(
            result.unwrap_err().kind(),
            if unavailable {
                ErrorKind::Unsupported
            } else {
                ErrorKind::InvalidData
            }
        );
        assert_eq!(
            cache.open_child(OsStr::new(name))?.root_identity(),
            identity
        );
    }
    Ok(())
}

#[test]
fn publish_parent_flush_failure_preserves_renamed_identity() -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;

    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };

    let home = tempfile::tempdir()?;
    let parent = WindowsCacheDir::hold_home(home.path())?;
    let stage = parent.begin_stage(OsStr::new("stage"))?;
    let identity = stage.root().root_identity();
    let name = OsStr::new("published");
    let mut blocker = None;
    let published = stage.publish_checked(
        name,
        |at_rename| {
            assert_eq!(at_rename.open_child(name)?.root_identity(), identity);
            blocker = Some(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(at_rename.path())?,
            );
            let error = at_rename.sync().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
            Err(error)
        },
        |_, _| panic!("publication must stop at the failed parent flush"),
    );
    assert_eq!(published.unwrap_err().kind(), ErrorKind::Other);
    assert_eq!(parent.open_child(name)?.root_identity(), identity);
    assert_eq!(
        parent.sync().unwrap_err().raw_os_error(),
        Some(ERROR_SHARING_VIOLATION as i32)
    );
    assert_eq!(parent.open_child(name)?.root_identity(), identity);
    drop(blocker.expect("parent write sharing was denied after rename"));
    parent.sync()?;
    assert_eq!(parent.open_child(name)?.root_identity(), identity);
    Ok(())
}

#[test]
fn lock_file_cannot_be_replaced_while_held() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let cache = WindowsCacheDir::hold_home(home.path())?;
    let name = OsStr::new("cache.lock");
    let file = cache.open_or_create_lock(name)?;
    assert!(try_exclusive_lock(&file)?);
    let lock = FileLock::from_locked(file);
    let contender = cache.open_or_create_lock(name)?;
    assert!(!try_exclusive_lock(&contender)?);
    assert!(fs::rename(cache.path().join(name), cache.path().join("other.lock")).is_err());
    drop(lock);
    assert!(try_exclusive_lock(&contender)?);
    let _lock = FileLock::from_locked(contender);
    Ok(())
}
