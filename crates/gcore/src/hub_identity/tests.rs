use uuid::Uuid;

#[cfg(unix)]
use super::ensure_personal_marker;
use super::{
    lowest_free_ref, python_platform_system, system_session_external_id, system_session_id,
};

const MACHINE: &str = "21000000-0000-4000-8000-000000000002";

/// Python's `uuid.uuid5(uuid.NAMESPACE_URL, "gobby://system-session/<MACHINE>")`, printed once by
/// the checkout's interpreter.
const PYTHON_SYSTEM_SESSION_ID: &str = "1b2e3c51-949f-577a-9ae7-b7e8e8bce4e2";

#[test]
fn system_session_ids_match_python() {
    let machine = Uuid::parse_str(MACHINE).expect("the fixture machine id parses");

    assert_eq!(
        system_session_id(machine).to_string(),
        PYTHON_SYSTEM_SESSION_ID
    );
    assert_eq!(
        system_session_external_id(machine),
        "system:21000000-0000-4000-8000-000000000002"
    );
}

#[test]
fn platform_names_are_pythons() {
    let cases = [
        ("macos", "Darwin"),
        ("linux", "Linux"),
        ("windows", "Windows"),
        ("freebsd", "FreeBSD"),
    ];
    for (rust_name, python_name) in cases {
        assert_eq!(
            python_platform_system(rust_name),
            python_name,
            "{rust_name}"
        );
    }
}

#[cfg(unix)]
const CREATED_AT: &str = "2026-01-02T03:04:05+00:00";

/// The names in `dir`, sorted; an unreadable directory is a test failure.
#[cfg(unix)]
fn entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| {
            entry
                .expect("a directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// A files_home whose `_personal` or `_personal/.gobby` is a symlink to a directory outside it.
#[cfg(unix)]
#[test]
fn a_symlinked_personal_or_gobby_directory_is_refused_and_not_written_through() {
    for linked in ["_personal", "_personal/.gobby"] {
        let temp = tempfile::tempdir().expect("a temp dir");
        let home = temp.path().join("files");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(home.join("_personal")).expect("create files_home");
        std::fs::create_dir(&outside).expect("create the link target");
        if linked == "_personal" {
            std::fs::remove_dir(home.join("_personal")).expect("drop _personal");
        }
        std::os::unix::fs::symlink(&outside, home.join(linked)).expect("plant the symlink");

        let result = ensure_personal_marker(&home, CREATED_AT);

        assert!(
            result.is_err(),
            "{linked}: a symlink is refused: {result:?}"
        );
        assert_eq!(
            entries(&outside),
            Vec::<String>::new(),
            "{linked}: nothing is written through the symlink"
        );
    }
}

/// A files_home that is itself a symlink to a directory elsewhere.
#[cfg(unix)]
#[test]
fn a_symlinked_files_home_is_refused_and_not_written_through() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let home = temp.path().join("files");
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside).expect("create the link target");
    std::os::unix::fs::symlink(&outside, &home).expect("plant the symlink");

    let result = ensure_personal_marker(&home, CREATED_AT);

    assert!(
        result.is_err(),
        "a symlinked files_home is refused: {result:?}"
    );
    assert_eq!(
        entries(&outside),
        Vec::<String>::new(),
        "nothing is written through the symlinked files_home"
    );
}

#[test]
fn lowest_free_ref_reuses_gaps() {
    assert_eq!(lowest_free_ref(&[0, 1, 3]), 2);
    assert_eq!(lowest_free_ref(&[]), 0);
    assert_eq!(lowest_free_ref(&[0, 1]), 2);
}
