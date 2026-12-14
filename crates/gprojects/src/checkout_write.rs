//! Checkout write publication boundary.

use std::ffi::OsStr;
use std::io;
use std::os::fd::OwnedFd;

use crate::user_document::Refused;

fn publish_file(
    _parent: &OwnedFd,
    _name: &OsStr,
    _content: &[u8],
    _sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> Result<(), Refused> {
    Err(Refused::Internal(
        "checkout publication is unavailable".into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use axum::http::StatusCode;

    use super::*;

    #[test]
    fn publication_commit_point_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let parent = fs::File::open(dir.path()).unwrap().into();
        let target = dir.path().join("fixture.txt");
        let sync_called = Cell::new(false);
        fs::create_dir(&target).unwrap();
        fs::write(target.join("preserved.txt"), b"complete predecessor").unwrap();
        let name = target.file_name().unwrap();

        let result = publish_file(&parent, name, b"complete replacement", |_| {
            sync_called.set(true);
            Ok(())
        });
        assert!(result.is_err());
        assert!(!sync_called.get());
        assert_eq!(
            fs::read(target.join("preserved.txt")).unwrap(),
            b"complete predecessor"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        fs::remove_dir_all(&target).unwrap();
        fs::write(&target, b"complete predecessor").unwrap();
        let result = publish_file(&parent, name, b"complete replacement", |_| {
            assert_eq!(fs::read(&target).unwrap(), b"complete replacement");
            Err(io::Error::other("fixture parent sync failure"))
        });
        let refusal = result.expect_err("post-publication sync failure must refuse");
        assert_eq!(
            refusal.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(fs::read(target).unwrap(), b"complete replacement");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
