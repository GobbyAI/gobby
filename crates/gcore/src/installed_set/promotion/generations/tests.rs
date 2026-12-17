use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::promotion_refusal;

const BINARY: &str = "gcode";
const VERSION: &str = "9.8.7";
const TEST_TOKEN: &str = "synthetic-window-token";
const FUTURE: &str = "2030-01-02T00:00:00.123456+00:00";
const HELD: &str = "promotion refused: the generation store is held by task synthetic-task in session synthetic-session until 2030-01-02T00:00:00.123456+00:00; pass its hold token";
const BURNED: &str = "promotion refused: gcode 9.8.7 is burned; a burned version is never promoted again, so bump the patch version";

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_893_456_000)
}

fn store(bin_dir: &Path, state: impl AsRef<[u8]>) {
    let directory = bin_dir.join("generations");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("state.json"), state).unwrap();
}

fn hold(expires_at: &str) -> Value {
    json!({
        "task_id": "synthetic-task",
        "session_id": "synthetic-session",
        "token": TEST_TOKEN,
        "expires_at": expires_at,
        "first_seq": 42,
    })
}

#[test]
fn missing_state_allows_promotion_and_creates_no_files() {
    let bin_dir = tempfile::tempdir().unwrap();
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now()),
        None
    );
    assert_eq!(fs::read_dir(bin_dir.path()).unwrap().count(), 0);
}

#[test]
fn ignores_unmanaged_binaries_even_with_invalid_state() {
    let bin_dir = tempfile::tempdir().unwrap();
    store(bin_dir.path(), "broken JSON");
    assert_eq!(
        promotion_refusal(bin_dir.path(), "local-tool", Some(VERSION), None, now()),
        None
    );
}

#[test]
fn refuses_malformed_json() {
    let bin_dir = tempfile::tempdir().unwrap();
    store(bin_dir.path(), "{");
    let refusal = promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now());
    assert!(
        refusal.as_deref().is_some_and(
            |reason| reason.starts_with("promotion refused: generation state is not JSON:")
        ),
        "{refusal:?}"
    );
}

#[test]
fn refuses_non_object_state() {
    let bin_dir = tempfile::tempdir().unwrap();
    store(bin_dir.path(), "[]");
    let refusal = promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now());
    assert!(
        refusal
            .as_deref()
            .is_some_and(|reason| reason
                .starts_with("promotion refused: generation state is not an object:")),
        "{refusal:?}"
    );
}

#[test]
fn refuses_a_non_file_state_without_reading_it() {
    let bin_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(bin_dir.path().join("generations/state.json")).unwrap();
    let refusal = promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now());
    assert!(
        refusal.as_deref().is_some_and(
            |reason| reason.starts_with("promotion refused: generation state is unreadable:")
        ),
        "{refusal:?}"
    );
}

#[test]
fn refuses_a_malformed_burned_version_map() {
    let bin_dir = tempfile::tempdir().unwrap();
    store(bin_dir.path(), r#"{"burned":{"gcode":[]}}"#);
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now()).as_deref(),
        Some("promotion refused: generation state gcode is not an object")
    );
}

#[test]
fn burn_takes_precedence_even_with_the_matching_hold_token() {
    let bin_dir = tempfile::tempdir().unwrap();
    let state = json!({"burned": { BINARY: { VERSION: {} } }, "hold": hold(FUTURE)});
    store(bin_dir.path(), state.to_string());
    assert_eq!(
        promotion_refusal(
            bin_dir.path(),
            BINARY,
            Some(VERSION),
            Some(TEST_TOKEN),
            now()
        )
        .as_deref(),
        Some(BURNED)
    );
}

#[test]
fn an_unburned_version_with_the_matching_hold_token_is_allowed() {
    let bin_dir = tempfile::tempdir().unwrap();
    let state = json!({"burned": { BINARY: { "9.8.6": {} } }, "hold": hold(FUTURE)});
    let serialized = state.to_string();
    store(bin_dir.path(), &serialized);
    assert_eq!(
        promotion_refusal(
            bin_dir.path(),
            BINARY,
            Some(VERSION),
            Some(TEST_TOKEN),
            now()
        ),
        None
    );
    assert_eq!(
        fs::read_to_string(bin_dir.path().join("generations/state.json")).unwrap(),
        serialized
    );
}

#[test]
fn an_active_hold_rejects_missing_and_incorrect_tokens_without_disclosing_them() {
    let bin_dir = tempfile::tempdir().unwrap();
    store(bin_dir.path(), json!({"hold": hold(FUTURE)}).to_string());
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, None, None, now()).as_deref(),
        Some(HELD)
    );
    assert_eq!(
        promotion_refusal(
            bin_dir.path(),
            BINARY,
            Some(VERSION),
            Some("incorrect"),
            now()
        )
        .as_deref(),
        Some(HELD)
    );
}

#[test]
fn expiry_boundary_uses_the_instant_in_the_timestamp_offset() {
    let bin_dir = tempfile::tempdir().unwrap();
    let state = json!({"hold": hold("2030-01-01T05:30:00+05:30")});
    store(bin_dir.path(), state.to_string());
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now()),
        None
    );
}

#[test]
fn naive_expiry_is_evaluated_as_utc() {
    let bin_dir = tempfile::tempdir().unwrap();
    let state = json!({"hold": hold("2030-01-01T00:00:00")});
    store(bin_dir.path(), state.to_string());
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now()),
        None
    );
}

#[test]
fn malformed_expiry_stays_held_and_can_still_accept_the_matching_token() {
    let bin_dir = tempfile::tempdir().unwrap();
    let state = json!({"hold": hold("invalid")});
    store(bin_dir.path(), state.to_string());
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now()).as_deref(),
        Some(
            "promotion refused: the generation store is held by task synthetic-task in session synthetic-session until invalid; pass its hold token"
        )
    );
    assert_eq!(
        promotion_refusal(
            bin_dir.path(),
            BINARY,
            Some(VERSION),
            Some(TEST_TOKEN),
            now()
        ),
        None
    );
}

#[test]
fn refuses_non_object_hold() {
    let bin_dir = tempfile::tempdir().unwrap();
    store(bin_dir.path(), r#"{"hold":true}"#);
    assert_eq!(
        promotion_refusal(bin_dir.path(), BINARY, Some(VERSION), None, now()).as_deref(),
        Some("promotion refused: generation hold is not an object")
    );
}
