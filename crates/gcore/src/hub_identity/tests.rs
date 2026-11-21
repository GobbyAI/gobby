use uuid::Uuid;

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

#[test]
fn lowest_free_ref_reuses_gaps() {
    assert_eq!(lowest_free_ref(&[0, 1, 3]), 2);
    assert_eq!(lowest_free_ref(&[]), 0);
    assert_eq!(lowest_free_ref(&[0, 1]), 2);
}
