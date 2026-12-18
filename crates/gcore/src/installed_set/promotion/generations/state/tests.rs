use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{
    burn_version, clear_hold, extend_hold, extend_pin, find_generation, hold_status, list_pins,
    pin_generation, set_hold, unpin_generation,
};
use crate::installed_set::promotion::generations::promotion_refusal;

const DAY: u64 = 86_400;
const NOW: &str = "2030-01-01T00:00:00+00:00";
const TOMORROW: &str = "2030-01-02T00:00:00+00:00";
const LATER: &str = "2030-01-03T00:00:00+00:00";
const YESTERDAY: &str = "2029-12-31T00:00:00+00:00";
const PYTHON_TOKEN: &str = "synthetic-window-token";
const FIRST: &str = "000001-20291231T000000Z";
const SECOND: &str = "000002-20291231T000000Z";

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_893_456_000)
}

fn days(count: u64) -> SystemTime {
    now() + Duration::from_secs(count * DAY)
}

fn state_path(bin_dir: &Path) -> std::path::PathBuf {
    bin_dir.join("generations").join("state.json")
}

fn write_state(bin_dir: &Path, state: &Value) {
    fs::create_dir_all(bin_dir.join("generations")).unwrap();
    fs::write(state_path(bin_dir), state.to_string()).unwrap();
}

fn read_state(bin_dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(state_path(bin_dir)).unwrap()).unwrap()
}

fn python_hold(expires_at: &str) -> Value {
    json!({
        "task_id": "synthetic-task",
        "session_id": "synthetic-session",
        "token": PYTHON_TOKEN,
        "set_at": YESTERDAY,
        "expires_at": expires_at,
        "first_seq": 4,
    })
}

fn generation(bin_dir: &Path, id: &str, seq: u64, name: &str, sha256: &str) {
    let directory = bin_dir.join("generations").join(id);
    fs::create_dir_all(&directory).unwrap();
    let manifest = json!({
        "format": 1, "seq": seq, "id": id,
        "members": { (name): { "sha256": sha256 } },
    });
    fs::write(directory.join("manifest.json"), manifest.to_string()).unwrap();
}

fn digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    use sha2::{Digest as _, Sha256};

    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
}

fn install(bin_dir: &Path, name: &str, bytes: &[u8]) {
    fs::write(
        bin_dir.join(crate::installed_set::native_bin_name(name)),
        bytes,
    )
    .unwrap();
}

#[test]
fn set_hold_retains_the_installed_set_and_writes_the_python_hold_record() {
    let bin = tempfile::tempdir().unwrap();
    install(bin.path(), "gcode", b"installed code");

    let token = set_hold(bin.path(), "task-a", "session-a", days(1), now()).unwrap();

    assert_eq!(
        token.len(),
        43,
        "token_urlsafe(32) is 43 characters: {token:?}"
    );
    assert!(
        token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "token is base64url without padding: {token:?}"
    );
    let state = read_state(bin.path());
    assert_eq!(
        state["hold"],
        json!({
            "task_id": "task-a",
            "session_id": "session-a",
            "token": token,
            "set_at": NOW,
            "expires_at": TOMORROW,
            "first_seq": 1,
        })
    );
    assert_eq!(state["next_seq"], json!(2));
    assert_eq!(state["format"], json!(1));
    assert!(
        bin.path()
            .join("generations")
            .join("000001-20300101T000000Z")
            .join("manifest.json")
            .is_file()
    );
}

#[cfg(unix)]
#[test]
fn set_hold_keeps_the_state_holding_its_token_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;

    let bin = tempfile::tempdir().unwrap();
    set_hold(bin.path(), "task-a", "session-a", days(1), now()).unwrap();

    let mode = fs::metadata(state_path(bin.path()))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn set_hold_first_seq_is_the_lowest_generation_holding_installed_bytes() {
    let bin = tempfile::tempdir().unwrap();
    install(bin.path(), "gcode", b"installed code");
    install(bin.path(), "gdaemon", b"installed daemon");
    generation(bin.path(), FIRST, 1, "gcode", &digest(b"installed code"));
    generation(
        bin.path(),
        SECOND,
        2,
        "gdaemon",
        &digest(b"installed daemon"),
    );
    write_state(bin.path(), &json!({ "next_seq": 3 }));

    set_hold(bin.path(), "task-a", "session-a", days(1), now()).unwrap();

    let state = read_state(bin.path());
    assert_eq!(state["hold"]["first_seq"], json!(1));
    assert_eq!(
        state["next_seq"],
        json!(3),
        "unchanged installed bytes capture nothing"
    );
}

#[test]
fn set_hold_without_installed_members_holds_from_the_next_sequence() {
    let bin = tempfile::tempdir().unwrap();
    write_state(bin.path(), &json!({ "next_seq": 5 }));

    set_hold(bin.path(), "task-a", "session-a", days(1), now()).unwrap();

    let state = read_state(bin.path());
    assert_eq!(state["hold"]["first_seq"], json!(5));
    assert_eq!(state["next_seq"], json!(5));
}

#[test]
fn set_hold_refuses_an_unexpired_hold_and_writes_nothing() {
    let bin = tempfile::tempdir().unwrap();
    install(bin.path(), "gcode", b"installed code");
    write_state(bin.path(), &json!({ "hold": python_hold(TOMORROW) }));
    let before = fs::read(state_path(bin.path())).unwrap();

    let error = set_hold(bin.path(), "task-b", "session-b", days(2), now()).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("hold is already set by task synthetic-task until {TOMORROW}")
    );
    assert_eq!(fs::read(state_path(bin.path())).unwrap(), before);
    assert_eq!(
        fs::read_dir(bin.path().join("generations"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn set_hold_replaces_an_expired_hold() {
    let bin = tempfile::tempdir().unwrap();
    write_state(bin.path(), &json!({ "hold": python_hold(NOW) }));

    let token = set_hold(bin.path(), "task-b", "session-b", days(1), now()).unwrap();

    let hold = &read_state(bin.path())["hold"];
    assert_eq!(hold["task_id"], json!("task-b"));
    assert_eq!(hold["token"], json!(token));
    assert_ne!(token, PYTHON_TOKEN);
}

#[test]
fn set_hold_refuses_an_expiry_not_later_than_now_before_touching_the_store() {
    let bin = tempfile::tempdir().unwrap();
    install(bin.path(), "gcode", b"installed code");

    let error = set_hold(bin.path(), "task-a", "session-a", now(), now()).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("hold expiry {NOW} is not later than now")
    );
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 1);
}

#[test]
fn extend_hold_moves_the_expiry_of_a_python_hold_with_its_token() {
    let bin = tempfile::tempdir().unwrap();
    write_state(
        bin.path(),
        &json!({ "hold": python_hold(TOMORROW), "next_seq": 7 }),
    );

    extend_hold(bin.path(), PYTHON_TOKEN, days(2), now()).unwrap();

    let state = read_state(bin.path());
    assert_eq!(state["hold"], python_hold(LATER));
    assert_eq!(state["next_seq"], json!(7));
}

#[test]
fn extend_hold_refuses_without_a_hold_or_with_another_token() {
    let bin = tempfile::tempdir().unwrap();
    write_state(bin.path(), &json!({ "next_seq": 2 }));
    let error = extend_hold(bin.path(), PYTHON_TOKEN, days(2), now()).unwrap_err();
    assert_eq!(error.to_string(), "no generation hold is set to extend");

    write_state(bin.path(), &json!({ "hold": python_hold(TOMORROW) }));
    let before = fs::read(state_path(bin.path())).unwrap();
    let error = extend_hold(bin.path(), "another-token", days(2), now()).unwrap_err();
    assert_eq!(error.to_string(), "generation hold token does not match");
    assert_eq!(fs::read(state_path(bin.path())).unwrap(), before);

    let error = extend_hold(bin.path(), PYTHON_TOKEN, now(), now()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("hold expiry {NOW} is not later than now")
    );
}

#[test]
fn clear_hold_reports_whether_a_hold_was_stored() {
    let bin = tempfile::tempdir().unwrap();
    assert!(!clear_hold(bin.path()).unwrap());
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 0);

    write_state(bin.path(), &json!({ "hold": null, "next_seq": 3 }));
    assert!(!clear_hold(bin.path()).unwrap());

    write_state(
        bin.path(),
        &json!({ "hold": python_hold(TOMORROW), "next_seq": 3 }),
    );
    assert!(clear_hold(bin.path()).unwrap());
    let state = read_state(bin.path());
    assert_eq!(state["hold"], Value::Null);
    assert_eq!(state["next_seq"], json!(3));
}

#[test]
fn hold_status_omits_the_token_and_reports_expiry() {
    let bin = tempfile::tempdir().unwrap();
    assert_eq!(hold_status(bin.path(), now()).unwrap(), None);

    write_state(bin.path(), &json!({ "hold": python_hold(TOMORROW) }));
    assert_eq!(
        hold_status(bin.path(), now()).unwrap(),
        Some(json!({
            "task_id": "synthetic-task",
            "session_id": "synthetic-session",
            "set_at": YESTERDAY,
            "expires_at": TOMORROW,
            "first_seq": 4,
            "expired": false,
        }))
    );
    let expired = hold_status(bin.path(), days(1)).unwrap().unwrap();
    assert_eq!(expired["expired"], json!(true));

    write_state(bin.path(), &json!({ "hold": "held" }));
    let error = hold_status(bin.path(), now()).unwrap_err();
    assert_eq!(error.to_string(), "generation hold is not an object");
}

#[test]
fn find_generation_matches_an_id_or_a_sequence_number() {
    let bin = tempfile::tempdir().unwrap();
    generation(bin.path(), FIRST, 1, "gcode", &digest(b"one"));
    generation(bin.path(), SECOND, 2, "gcode", &digest(b"two"));

    assert_eq!(find_generation(bin.path(), FIRST).unwrap(), FIRST);
    assert_eq!(find_generation(bin.path(), "2").unwrap(), SECOND);
    let error = find_generation(bin.path(), "9").unwrap_err();
    assert_eq!(error.to_string(), "no generation matches '9'");
}

#[test]
fn pin_generation_writes_the_python_pin_record_and_refuses_a_second_pin() {
    let bin = tempfile::tempdir().unwrap();
    generation(bin.path(), FIRST, 1, "gcode", &digest(b"one"));
    generation(bin.path(), SECOND, 2, "gcode", &digest(b"two"));

    pin_generation(
        bin.path(),
        "2",
        days(1),
        Some("task-a"),
        Some("session-a"),
        now(),
    )
    .unwrap();
    pin_generation(bin.path(), FIRST, days(2), None, None, now()).unwrap();

    let state = read_state(bin.path());
    assert_eq!(
        state["pins"],
        json!({
            (SECOND): { "task_id": "task-a", "session_id": "session-a", "set_at": NOW, "until": TOMORROW },
            (FIRST): { "task_id": null, "session_id": null, "set_at": NOW, "until": LATER },
        })
    );
    let before = fs::read(state_path(bin.path())).unwrap();
    let error = pin_generation(bin.path(), SECOND, days(2), None, None, now()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("generation {SECOND} is already pinned")
    );
    let error = pin_generation(bin.path(), "9", days(2), None, None, now()).unwrap_err();
    assert_eq!(error.to_string(), "no generation matches '9'");
    let error = pin_generation(bin.path(), FIRST, now(), None, None, now()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("pin expiry {NOW} is not later than now")
    );
    assert_eq!(fs::read(state_path(bin.path())).unwrap(), before);
}

#[test]
fn extend_pin_keeps_the_owner_and_set_time() {
    let bin = tempfile::tempdir().unwrap();
    generation(bin.path(), FIRST, 1, "gcode", &digest(b"one"));
    generation(bin.path(), SECOND, 2, "gcode", &digest(b"two"));
    let pin = json!({ "task_id": "task-a", "session_id": "session-a", "set_at": YESTERDAY, "until": TOMORROW });
    write_state(bin.path(), &json!({ "pins": { (FIRST): pin } }));

    extend_pin(bin.path(), "1", days(2), now()).unwrap();

    assert_eq!(
        read_state(bin.path())["pins"][FIRST],
        json!({ "task_id": "task-a", "session_id": "session-a", "set_at": YESTERDAY, "until": LATER })
    );
    let error = extend_pin(bin.path(), SECOND, days(2), now()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("generation {SECOND} is not pinned")
    );
}

#[test]
fn unpin_generation_reports_whether_a_pin_was_stored() {
    let bin = tempfile::tempdir().unwrap();
    assert!(!unpin_generation(bin.path(), FIRST).unwrap());
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 0);

    let pin = json!({ "until": TOMORROW });
    write_state(
        bin.path(),
        &json!({ "pins": { (FIRST): pin.clone(), (SECOND): pin.clone() } }),
    );
    assert!(!unpin_generation(bin.path(), "000003-20291231T000000Z").unwrap());
    assert!(unpin_generation(bin.path(), FIRST).unwrap());
    assert_eq!(read_state(bin.path())["pins"], json!({ (SECOND): pin }));
}

#[test]
fn list_pins_marks_expired_pins_and_skips_non_object_entries() {
    let bin = tempfile::tempdir().unwrap();
    assert!(list_pins(bin.path(), now()).unwrap().is_empty());

    write_state(
        bin.path(),
        &json!({ "pins": {
            (FIRST): { "task_id": "task-a", "session_id": "session-a", "set_at": YESTERDAY, "until": TOMORROW },
            (SECOND): { "until": NOW },
            "000003-20291231T000000Z": "not a pin",
        } }),
    );

    let pins = list_pins(bin.path(), now()).unwrap();
    assert_eq!(
        Value::Object(pins),
        json!({
            (FIRST): { "task_id": "task-a", "session_id": "session-a", "set_at": YESTERDAY, "until": TOMORROW, "expired": false },
            (SECOND): { "task_id": null, "session_id": null, "set_at": null, "until": NOW, "expired": true },
        })
    );
}

#[test]
fn burn_version_keeps_the_first_burn_and_refuses_promotion_of_that_version() {
    let bin = tempfile::tempdir().unwrap();

    burn_version(bin.path(), "gcode", "9.8.7", Some(FIRST), now()).unwrap();
    burn_version(bin.path(), "gcode", "9.8.7", None, days(1)).unwrap();

    assert_eq!(
        read_state(bin.path())["burned"],
        json!({ "gcode": { "9.8.7": { "burned_at": NOW, "generation": FIRST } } })
    );
    assert_eq!(
        promotion_refusal(bin.path(), "gcode", Some("9.8.7"), None, now()).as_deref(),
        Some(
            "promotion refused: gcode 9.8.7 is burned; a burned version is never promoted again, so bump the patch version"
        )
    );
}

#[test]
fn burn_version_refuses_an_unmanaged_name_or_an_empty_version_without_writing() {
    let bin = tempfile::tempdir().unwrap();

    let error = burn_version(bin.path(), "local-tool", "1.0.0", None, now()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot burn 'local-tool': it is not a managed binary"
    );
    let error = burn_version(bin.path(), "gcode", "", None, now()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot burn 'gcode': the version is empty"
    );
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 0);
}
