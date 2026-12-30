use super::{DaemonEndpoint, DatastoreMode, read_daemon_endpoint_at, read_files_home_view_at};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn reads_bootstrap_with_files_home() {
    let dir = tempdir().unwrap();
    let owner = dir.path().join("owner.yaml");
    fs::write(
        &owner,
        "datastore_mode: local\nfiles_home: /var/lib/gobby/files\ndaemon_port: 61234\n",
    )
    .unwrap();
    let owner_view = read_files_home_view_at(&owner).unwrap();
    assert_eq!(owner_view.datastore_mode, DatastoreMode::Local);
    assert_eq!(
        owner_view.files_home.as_deref(),
        Some(Path::new("/var/lib/gobby/files"))
    );
    assert_eq!(owner_view.hub_daemon_url, None);
    let owner_endpoint = read_daemon_endpoint_at(&owner).unwrap();
    assert_eq!(owner_endpoint.port, 61234);

    let remote = dir.path().join("remote.yaml");
    fs::write(
        &remote,
        "datastore_mode: remote\nhub_daemon_url: http://hub.example.test:60887/\n",
    )
    .unwrap();
    let remote_view = read_files_home_view_at(&remote).unwrap();
    assert_eq!(remote_view.datastore_mode, DatastoreMode::Remote);
    assert_eq!(
        remote_view.hub_daemon_url.as_deref(),
        Some("http://hub.example.test:60887")
    );

    let missing = dir.path().join("missing.yaml");
    let missing_view = read_files_home_view_at(&missing).unwrap();
    assert_eq!(missing_view.files_home, None);
    assert_eq!(missing_view.hub_daemon_url, None);
    assert_eq!(
        read_daemon_endpoint_at(&missing).unwrap(),
        DaemonEndpoint::default()
    );

    let relative = dir.path().join("relative.yaml");
    fs::write(&relative, "datastore_mode: local\nfiles_home: files\n").unwrap();
    assert!(read_files_home_view_at(&relative).is_err());

    let tilde = dir.path().join("tilde.yaml");
    fs::write(&tilde, "datastore_mode: local\nfiles_home: ~/files\n").unwrap();
    assert!(read_files_home_view_at(&tilde).is_err());
}
