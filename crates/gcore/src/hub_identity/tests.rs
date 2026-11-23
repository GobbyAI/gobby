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

        let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());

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

/// The permission bits of `path`, read without following a symlink at its last component.
#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()))
        .permissions()
        .mode()
        & 0o7777
}

/// A files_home whose `_personal` is a symlink to an open directory outside it, holding the files
/// `plant` writes; returns the temp dir, files_home and the link target.
#[cfg(unix)]
fn linked_personal(
    plant: impl FnOnce(&std::path::Path),
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().expect("a temp dir");
    let home = temp.path().join("files");
    let outside = temp.path().join("outside");
    std::fs::create_dir(&home).expect("create files_home");
    std::fs::create_dir(&outside).expect("create the link target");
    plant(&outside);
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755))
        .expect("open the link target to 0755");
    assert_eq!(mode_of(&outside), 0o755, "the link target starts at 0755");
    std::os::unix::fs::symlink(&outside, home.join("_personal")).expect("plant the symlink");
    (temp, home, outside)
}

/// An empty link target: the step is refused and the target keeps its mode.
#[cfg(unix)]
#[test]
fn a_symlinked_personal_directory_is_refused_before_its_target_mode_changes() {
    let (_temp, home, outside) = linked_personal(|_| {});

    let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());

    assert_eq!(
        (result.is_err(), mode_of(&outside), entries(&outside)),
        (true, 0o755, Vec::<String>::new()),
        "refused, the target's mode unchanged and nothing written: {result:?}"
    );
}

/// A link target that already holds a valid marker: reading it through the link is no reason to
/// accept the link, so the step is still refused, and the target's mode and marker are unchanged.
#[cfg(unix)]
#[test]
fn a_symlinked_personal_directory_holding_a_valid_marker_is_refused_unchanged() {
    let marker = valid_marker();
    let (_temp, home, outside) = linked_personal(|target| {
        std::fs::create_dir(target.join(".gobby")).expect("create the target's .gobby");
        std::fs::write(target.join(".gobby").join("project.json"), &marker)
            .expect("write a valid marker in the target");
    });

    let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());
    let kept = std::fs::read_to_string(outside.join(".gobby").join("project.json"))
        .expect("read the target's marker");

    assert_eq!(
        (result.is_err(), mode_of(&outside), kept),
        (true, 0o755, marker),
        "refused, the target's mode and marker unchanged: {result:?}"
    );
}

/// A valid personal marker, in the bytes Python's writer leaves.
#[cfg(unix)]
fn valid_marker() -> String {
    format!(
        "{{\n  \"id\": \"{}\",\n  \"name\": \"_personal\",\n  \"created_at\": \"{CREATED_AT}\"\n}}\n",
        crate::project::PERSONAL_PROJECT_ID
    )
}

/// A real `_personal` whose `.gobby` is a symlink to a directory outside files_home holding a
/// valid marker: the marker read does not follow the link, so the step is refused and the
/// out-of-tree marker is unchanged.
#[cfg(unix)]
#[test]
fn a_symlinked_gobby_directory_holding_a_valid_marker_is_refused_unchanged() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let home = temp.path().join("files");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(home.join("_personal")).expect("create _personal");
    std::fs::create_dir(&outside).expect("create the link target");
    std::fs::write(outside.join("project.json"), valid_marker())
        .expect("write a valid marker in the target");
    std::os::unix::fs::symlink(&outside, home.join("_personal").join(".gobby"))
        .expect("plant the .gobby symlink");

    let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());
    let kept =
        std::fs::read_to_string(outside.join("project.json")).expect("read the target's marker");

    assert_eq!(
        (result.is_err(), kept),
        (true, valid_marker()),
        "a symlinked .gobby is refused and its target marker unchanged: {result:?}"
    );
}

/// A real `_personal/.gobby` whose `project.json` is a symlink to a valid marker file outside
/// files_home: the marker read opens it without following the link, so the step is refused and
/// the out-of-tree marker is unchanged.
#[cfg(unix)]
#[test]
fn a_symlinked_project_json_naming_a_valid_marker_is_refused_unchanged() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let home = temp.path().join("files");
    let gobby = home.join("_personal").join(".gobby");
    let outside = temp.path().join("outside.json");
    std::fs::create_dir_all(&gobby).expect("create _personal/.gobby");
    std::fs::write(&outside, valid_marker()).expect("write a valid marker outside files_home");
    std::os::unix::fs::symlink(&outside, gobby.join("project.json"))
        .expect("plant the project.json symlink");

    let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());
    let kept = std::fs::read_to_string(&outside).expect("read the outside marker");

    assert_eq!(
        (result.is_err(), kept),
        (true, valid_marker()),
        "a symlinked project.json is refused and its target marker unchanged: {result:?}"
    );
}

/// A `project.json` that is a directory or a FIFO is not a regular file: the step is refused
/// with the fixed text, nothing reads from the FIFO, and the entry is left in place.
#[cfg(unix)]
#[test]
fn a_project_json_that_is_a_directory_or_a_fifo_is_refused_and_left_in_place() {
    use std::os::unix::fs::FileTypeExt as _;

    let mut outcomes = Vec::new();
    for kind in ["directory", "fifo"] {
        let temp = tempfile::tempdir().expect("a temp dir");
        let home = temp.path().join("files");
        let gobby = home.join("_personal").join(".gobby");
        let marker = gobby.join("project.json");
        std::fs::create_dir_all(&gobby).expect("create _personal/.gobby");
        if kind == "directory" {
            std::fs::create_dir(&marker).expect("make project.json a directory");
        } else {
            let path = std::ffi::CString::new(marker.as_os_str().as_encoded_bytes())
                .expect("a temp path has no NUL");
            // SAFETY: `path` is a valid NUL-terminated C string that outlives the call.
            let status = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
            assert_eq!(status, 0, "make project.json a FIFO");
        }

        let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());
        let file_type = std::fs::symlink_metadata(&marker)
            .expect("stat project.json")
            .file_type();
        outcomes.push((
            kind,
            result.map_err(|error| error.to_string()),
            file_type.is_dir(),
            file_type.is_fifo(),
        ));
    }

    let refused =
        Err("cannot open files_home descendant: project.json is not a regular file".to_owned());
    assert_eq!(
        outcomes,
        vec![
            ("directory", refused.clone(), true, false),
            ("fifo", refused, false, true),
        ],
        "a non-regular project.json is refused and left as it was"
    );
}

/// A `_personal` directory its owner cannot read is set to 0700 and gets its marker, as Python's
/// chmod of the path repairs it.
#[cfg(unix)]
#[test]
fn an_unreadable_personal_directory_is_set_to_0700_and_gets_its_marker() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().expect("a temp dir");
    let home = temp.path().join("files");
    let personal = home.join("_personal");
    std::fs::create_dir_all(&personal).expect("create _personal");
    std::fs::set_permissions(&personal, std::fs::Permissions::from_mode(0o000))
        .expect("close _personal to 0000");

    let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());
    let mode = mode_of(&personal);
    std::fs::set_permissions(&personal, std::fs::Permissions::from_mode(0o700))
        .expect("reopen _personal for cleanup");

    assert_eq!(
        (result.is_ok(), mode, entries(&personal.join(".gobby"))),
        (true, 0o700, vec!["project.json".to_owned()]),
        "repaired and published: {result:?}"
    );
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

    let result = ensure_personal_marker(&home, CREATED_AT, &mut Vec::new());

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

/// The marker step logs nothing itself: a marker that is not JSON returns Python's two repair
/// warnings, one with the wrong identity returns only the repair warning, and a valid one none.
#[cfg(unix)]
#[test]
fn marker_repairs_return_pythons_warnings_in_order() {
    use super::{IdentityNotice, NoticeLevel};

    let valid = format!(
        "{{\"id\": \"{}\", \"name\": \"_personal\", \"created_at\": \"{CREATED_AT}\"}}",
        crate::project::PERSONAL_PROJECT_ID
    );
    let cases = [
        ("not json", "not json\n".to_owned(), 2),
        ("wrong identity", "{\"id\": \"other\"}\n".to_owned(), 1),
        ("valid", valid, 0),
    ];
    for (label, content, expected_count) in cases {
        let temp = tempfile::tempdir().expect("a temp dir");
        let home = temp.path().join("files");
        let directory = home.join("_personal").join(".gobby");
        std::fs::create_dir_all(&directory).expect("create the marker directory");
        let marker = directory.join("project.json");
        std::fs::write(&marker, &content).expect("plant the marker");
        let mut notices = Vec::new();

        let result = ensure_personal_marker(&home, CREATED_AT, &mut notices);

        let shown = marker.display();
        let decode = serde_json::from_str::<serde_json::Value>(&content)
            .err()
            .map(|error| format!("Rewriting corrupt personal project.json {shown}: {error}"));
        let repair = format!(
            "Repairing personal project.json {shown}: expected id {} and name _personal",
            crate::project::PERSONAL_PROJECT_ID
        );
        let expected: Vec<IdentityNotice> = decode
            .into_iter()
            .chain(std::iter::once(repair))
            .map(|text| IdentityNotice::new(NoticeLevel::Warn, text))
            .take(expected_count)
            .collect();
        assert!(result.is_ok(), "{label}: {result:?}");
        assert_eq!(notices, expected, "{label}");
    }
}

#[test]
fn lowest_free_ref_reuses_gaps() {
    assert_eq!(lowest_free_ref(&[0, 1, 3]), 2);
    assert_eq!(lowest_free_ref(&[]), 0);
    assert_eq!(lowest_free_ref(&[0, 1]), 2);
}
