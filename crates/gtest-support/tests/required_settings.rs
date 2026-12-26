//! A test that needs an isolated store fails when the store's setting is missing. It never returns
//! early and passes.

use std::process::Command;

use gobby_test_support::{
    falkor_store::isolated_falkor, full_daemon::test_hub_url_or_skip,
    hub_guard::database_url_for_tests,
};

/// Runs one of the ignored rows below in a child without `setting`, or with it set to `value`, and
/// returns whether that row passed, with its output.
fn run_without(row: &str, setting: &str, value: Option<&str>) -> (bool, String) {
    let mut child = Command::new(std::env::current_exe().expect("this test binary"));
    child.args([
        "--exact",
        &format!("required_settings::{row}"),
        "--ignored",
        "--nocapture",
    ]);
    match value {
        Some(value) => child.env(setting, value),
        None => child.env_remove(setting),
    };
    let output = child.output().expect("run the child row");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("running 1 test"),
        "the child ran no row: {text}"
    );
    (output.status.success(), text)
}

#[test]
#[ignore = "a child row: the_shared_hub_url_is_required runs it"]
fn child_shared_hub_url() {
    // test-quality: allow NO_ASSERTION -- a child row whose result the parent row asserts on
    let _ = database_url_for_tests();
}

#[test]
#[ignore = "a child row: the_full_daemon_hub_url_is_required runs it"]
fn child_full_daemon_hub_url() {
    // test-quality: allow NO_ASSERTION -- a child row whose result the parent row asserts on
    let _ = test_hub_url_or_skip(&|name| std::env::var(name).ok());
}

#[test]
#[ignore = "a child row: the_graph_store_password_is_required runs it"]
fn child_graph_store() {
    // test-quality: allow NO_ASSERTION -- a child row whose result the parent row asserts on
    let _ = isolated_falkor();
}

#[test]
fn the_shared_hub_url_is_required() {
    let (passed, text) = run_without("child_shared_hub_url", "DATABASE_URL", None);
    assert!(!passed, "a row without a hub passed: {text}");
    assert!(text.contains("DATABASE_URL is not set"), "{text}");
}

#[test]
fn the_full_daemon_hub_url_is_required() {
    for value in [None, Some(""), Some(" ")] {
        let (passed, text) = run_without("child_full_daemon_hub_url", "DATABASE_URL", value);
        assert!(!passed, "{value:?}: a row without a hub passed: {text}");
        assert!(text.contains("DATABASE_URL is not set"), "{text}");
    }
}

#[test]
fn the_graph_store_password_is_required() {
    for value in [None, Some("")] {
        let (passed, text) = run_without("child_graph_store", "GOBBY_TEST_FALKOR_PASSWORD", value);
        assert!(!passed, "{value:?}: a row without a store passed: {text}");
        assert!(
            text.contains("GOBBY_TEST_FALKOR_PASSWORD is not set"),
            "{text}"
        );
    }
}
