use super::{file_identity, process_usage};

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn current_process_usage_has_native_measurements() {
    let usage = process_usage();
    assert!(usage.rss_bytes.is_some_and(|rss| rss > 0), "positive RSS");
    #[cfg(unix)]
    assert!(
        usage.open_fds.is_some_and(|fds| fds > 0),
        "positive fd count"
    );
    #[cfg(windows)]
    assert_eq!(usage.open_fds, None);
}

#[test]
#[cfg(any(unix, windows))]
fn existing_files_have_stable_distinct_identities() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::write(&first, b"first").expect("first file");
    std::fs::write(&second, b"second").expect("second file");
    let identity = file_identity(&first).expect("first identity");
    assert_eq!(file_identity(&first), Some(identity));
    assert_ne!(file_identity(&second).expect("second identity"), identity);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::metadata(&first).expect("metadata");
        assert_eq!(identity, (metadata.dev(), metadata.ino()));
    }
}

#[test]
fn missing_file_has_no_identity() {
    let directory = tempfile::tempdir().expect("temporary directory");
    assert_eq!(file_identity(&directory.path().join("missing")), None);
}
