use std::cell::Cell;
use std::fs;
use std::io;
use std::path::PathBuf;

use gobby_core::durable_file::exclusive_file_lock;
use serde_yaml::Mapping;
use tempfile::TempDir;

use super::{
    AdoptionError, PENDING, RotationError, URL, finalize, publish_bootstrap_expecting,
    read_regular_bootstrap,
};

const OLD_URL: &str = "postgresql://gobby:old-7f3a@127.0.0.1:1/hub";
const NEW_URL: &str = "postgresql://gobby:new-7f3a@127.0.0.1:1/hub";

fn prepared() -> (TempDir, PathBuf, Mapping) {
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("bootstrap.yaml");
    let files_home = home.path().join("files");
    fs::write(
        &path,
        format!(
            "hub_backend: postgres\ndatastore_mode: local\nfiles_home: {}\n{URL}: {OLD_URL}\n\
             {PENDING}:\n  role: gobby\n  pending_password: new-7f3a\n  \
             previous_password: old-7f3a\n",
            files_home.display()
        ),
    )
    .expect("bootstrap");
    let data = read_regular_bootstrap(&path).expect("bootstrap");
    (home, path, data)
}

fn text(result: Result<(), RotationError>) -> String {
    result.expect_err("a failed publication").to_string()
}

/// The server has the new password by now, so the pair with both has to be back in the file.
#[test]
fn a_failed_publication_restores_the_pending_pair() {
    for takes_effect in [true, false] {
        let (_home, path, prepared) = prepared();
        let lock = exclusive_file_lock(&path).expect("lock");
        let calls = Cell::new(0);
        let result = finalize(
            &prepared,
            NEW_URL,
            || read_regular_bootstrap(&path),
            |data, expected| {
                calls.set(calls.get() + 1);
                if calls.get() > 1 {
                    return publish_bootstrap_expecting(&lock, &path, data, expected);
                }
                if takes_effect {
                    publish_bootstrap_expecting(&lock, &path, data, expected)?;
                    let visible = read_regular_bootstrap(&path)?;
                    assert_eq!(visible.get(URL), Some(&NEW_URL.into()));
                }
                Err(AdoptionError::Io(io::Error::other("no sync")))
            },
        );
        assert_eq!(
            text(result),
            "phase=finalize pending-restored; COMMIT was observed and the pending pair was \
             durably restored. Re-run `gobby datastores rotate-password postgres` to resume. \
             (no sync)",
            "takes effect: {takes_effect}"
        );
        assert_eq!(calls.get(), 2);
        let visible = read_regular_bootstrap(&path).expect("bootstrap");
        assert!(visible == prepared, "takes effect: {takes_effect}");
    }
}

#[test]
fn another_writers_credentials_are_left_alone() {
    let (_home, path, prepared) = prepared();
    let mut foreign = prepared.clone();
    foreign.insert(
        URL.into(),
        "postgresql://gobby:foreign-7f3a@127.0.0.1:1/hub".into(),
    );
    let calls = Cell::new(0);
    let result = finalize(
        &prepared,
        NEW_URL,
        || Ok(foreign.clone()),
        |_, _| {
            calls.set(calls.get() + 1);
            Err(AdoptionError::Io(io::Error::other("no sync")))
        },
    );
    assert_eq!(
        text(result),
        "phase=finalize indeterminate-publication; durable pending restoration could not be \
         proved. Re-run `gobby datastores rotate-password postgres` to resume if pending is \
         present; otherwise reconcile the canonical bootstrap before retrying. \
         (publication=no sync, restoration=credential state changed during publication)"
    );
    assert_eq!(calls.get(), 1);
    assert!(read_regular_bootstrap(&path).expect("bootstrap") == prepared);
}
