use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{GenerationLock, promotion_refusal, retain_outgoing, retention_refusal};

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
fn install_fixture(bin_dir: &Path, name: &str, bytes: &[u8]) {
    std::fs::write(
        bin_dir.join(crate::installed_set::native_bin_name(name)),
        bytes,
    )
    .unwrap();
}

fn read_fixture_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn fixture_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    use sha2::{Digest as _, Sha256};

    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes).iter() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

#[test]
fn capture_writes_a_python_generation_with_detached_binary_and_matching_provenance() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    let binary = crate::installed_set::native_bin_name("gclient");
    let alias = crate::installed_set::native_bin_name("gobby");
    install_fixture(root, "gclient", b"outgoing client");
    install_fixture(root, "gobby", b"outgoing alias");
    install_fixture(root, "gdaemon", b"outgoing daemon");
    let schema = serde_json::json!({"marker": "synthetic schema"});
    std::fs::write(
        root.join(".gdaemon-schema-identity.json"),
        schema.to_string(),
    )
    .unwrap();
    let receipt = serde_json::json!({"version": "1.2.3", "source_identity": "synthetic source"});
    std::fs::write(
        root.join(".gclient-release-identity.json"),
        receipt.to_string(),
    )
    .unwrap();
    store(root, serde_json::json!({"hold": hold(FUTURE)}).to_string());

    let mut lock = GenerationLock::acquire(root).unwrap();
    lock.record_promotion(&["gclient"], Some("synthetic commit"), &[], now())
        .unwrap();
    let id = lock
        .retain_outgoing(&["gclient", "gdaemon"], now())
        .unwrap();
    assert_eq!(id.as_deref(), Some("000001-20300101T000000Z"));
    let generation = root.join("generations").join(id.unwrap());
    let contents = read_fixture_json(&generation.join("manifest.json"));
    assert_eq!(contents["format"], 1);
    assert_eq!(contents["seq"], 1);
    assert_eq!(contents["schema_identity"], schema);
    let member = &contents["members"]["gclient"];
    assert_eq!(member["sha256"], fixture_digest(b"outgoing client"));
    assert_eq!(member["version"], "1.2.3");
    assert_eq!(member["source_identity"], "synthetic source");
    assert_eq!(member["source_commit"], "synthetic commit");
    assert_eq!(member["session_id"], "synthetic-session");
    assert_eq!(member["task_id"], "synthetic-task");
    assert_eq!(member["alias"], true);
    assert_eq!(
        member["files"],
        serde_json::json!([".gclient-release-identity.json", binary, alias])
    );
    assert_eq!(
        std::fs::read(generation.join(&alias)).unwrap(),
        b"outgoing alias"
    );
    assert_eq!(
        read_fixture_json(&generation.join(".gdaemon-schema-identity.json")),
        schema
    );
    assert_eq!(
        read_fixture_json(&root.join("generations/state.json"))["next_seq"],
        2
    );

    install_fixture(root, "gclient", b"a changed client");
    assert_eq!(
        std::fs::read(generation.join(&binary)).unwrap(),
        b"outgoing client"
    );
    let next = lock.retain_outgoing(&["gclient"], now()).unwrap().unwrap();
    let contents = read_fixture_json(&root.join("generations").join(next).join("manifest.json"));
    assert!(contents["members"]["gclient"]["source_commit"].is_null());
}

#[test]
fn records_member_commits_and_preserves_existing_state() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    install_fixture(root, "gcode", b"installed code");
    let prior = serde_json::json!({"next_seq": 9, "installed": {"ghook": {"version": "8"}}, "external": ["preserve"]});
    store(root, prior.to_string());
    let mut lock = GenerationLock::acquire(root).unwrap();
    lock.record_promotion(
        &["gcode", "gdaemon", "unmanaged"],
        Some("shared"),
        &[("gdaemon", Some("override"))],
        now(),
    )
    .unwrap();
    let updated = read_fixture_json(&root.join("generations/state.json"));
    assert_eq!(
        updated["installed"]["gcode"]["sha256"],
        fixture_digest(b"installed code")
    );
    assert_eq!(updated["installed"]["gcode"]["source_commit"], "shared");
    assert_eq!(updated["installed"]["gdaemon"]["source_commit"], "override");
    assert!(updated["installed"]["gdaemon"]["sha256"].is_null());
    assert!(updated["installed"].get("unmanaged").is_none());
    assert_eq!(updated["installed"]["ghook"], prior["installed"]["ghook"]);
    assert_eq!(updated["next_seq"], prior["next_seq"]);
    assert_eq!(updated["external"], prior["external"]);
    assert_eq!(updated["format"], 1);
}

#[test]
fn a_distinct_lock_descriptor_excludes_generation_writers() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    let writer = GenerationLock::acquire(root).unwrap();
    let peer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".locks/generations.lock"));
    assert!(
        peer.is_ok(),
        "keeper must use the shared generation lock carrier"
    );
    let peer = peer.unwrap();
    assert!(!crate::durable_file::try_exclusive_lock(&peer).unwrap());
    drop(writer);
    assert!(crate::durable_file::try_exclusive_lock(&peer).unwrap());
}

#[test]
fn generation_capture_can_skip_a_contended_store_when_installed_bytes_are_already_kept() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    assert_eq!(retain_outgoing(root, &["gcode"], now()).unwrap(), None);
    assert!(!root.join("generations").exists());
    install_fixture(root, "gcode", b"same installed bytes");
    let mut lock = GenerationLock::acquire(root).unwrap();
    let captured = lock.retain_outgoing(&["gcode"], now()).unwrap();
    assert!(captured.is_some());
    assert_eq!(retain_outgoing(root, &["gcode"], now()).unwrap(), None);
}

#[test]
fn generation_preflight_reports_invalid_state_without_publishing_a_capture() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    store(root, br#"{"next_seq": 0}"#);
    install_fixture(root, "gcode", b"outgoing code");
    let refusal = retention_refusal(root, now());
    assert!(
        refusal
            .as_deref()
            .is_some_and(|error| error.contains("next_seq"))
    );
    let mut lock = GenerationLock::acquire(root).unwrap();
    assert!(lock.retain_outgoing(&["gcode"], now()).is_err());
    assert_eq!(
        std::fs::read_dir(root.join("generations")).unwrap().count(),
        1
    );
}

#[test]
fn malformed_pin_refuses_capture_without_pruning_its_generation() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    let id = |seq| format!("{seq:06}-20291231T000000Z");
    let state = json!({"pins": {(id(1)): {"until": "invalid"}}});
    store(root, state.to_string());
    for seq in 1..=4 {
        let directory = root.join("generations").join(id(seq));
        fs::create_dir(&directory).unwrap();
        let manifest = json!({"format": 1, "seq": seq, "members": {"gcode": {}}});
        fs::write(directory.join("manifest.json"), manifest.to_string()).unwrap();
    }
    install_fixture(root, "gcode", b"outgoing code");

    let refusal = retention_refusal(root, now()).unwrap();
    assert!(refusal.contains("invalid time in a pin"));
    let error = retain_outgoing(root, &["gcode"], now()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    let generations = root.join("generations");
    assert!(generations.join(id(1)).join("manifest.json").is_file());
    assert_eq!(fs::read_dir(&generations).unwrap().count(), 5);
    assert_eq!(read_fixture_json(&generations.join("state.json")), state);
}

#[test]
fn capture_recovers_sequence_and_prunes_only_unprotected_generations() {
    let bin = tempfile::tempdir().unwrap();
    let root = bin.path();
    install_fixture(root, "gdaemon", b"current daemon");
    install_fixture(root, "gcode", b"new code");
    let generations = root.join("generations");
    std::fs::create_dir(&generations).unwrap();
    let id = |seq| format!("{seq:06}-20291231T000000Z");
    let fixtures = [
        (1, "gdaemon", b"current daemon".as_slice()),
        (2, "gcode", b"pinned".as_slice()),
        (3, "gcode", b"expired pin".as_slice()),
        (4, "gclient", b"only client capture".as_slice()),
        (5, "gdaemon", b"covered by hold".as_slice()),
        (6, "gdaemon", b"daemon six".as_slice()),
        (7, "gdaemon", b"daemon seven".as_slice()),
        (8, "gdaemon", b"daemon eight".as_slice()),
        (9, "gcode", b"code nine".as_slice()),
        (10, "gcode", b"code ten".as_slice()),
    ];
    for (seq, name, bytes) in fixtures {
        let generation = generations.join(id(seq));
        std::fs::create_dir(&generation).unwrap();
        let manifest = serde_json::json!({
            "format": 1, "seq": seq, "id": id(seq),
            "members": { (name): {"sha256": fixture_digest(bytes)} },
        });
        std::fs::write(generation.join("manifest.json"), manifest.to_string()).unwrap();
    }
    std::fs::create_dir(generations.join(".incomplete-capture")).unwrap();
    let mut active_hold = hold(FUTURE);
    active_hold["first_seq"] = 5.into();
    let state = serde_json::json!({
        "next_seq": 2,
        "hold": active_hold,
        "pins": {
            (id(2)): { "until": FUTURE },
            (id(3)): { "until": "2030-01-01T00:00:00+00:00" },
        },
    });
    std::fs::write(generations.join("state.json"), state.to_string()).unwrap();

    let captured = retain_outgoing(root, &["gcode"], now()).unwrap();
    assert_eq!(captured.as_deref(), Some("000011-20300101T000000Z"));
    assert!(!generations.join(id(3)).exists());
    assert!(!generations.join(".incomplete-capture").exists());
    for seq in [1, 2, 4, 5, 6, 7, 8, 9, 10] {
        assert!(
            generations.join(id(seq)).is_dir(),
            "lost protected generation {seq}"
        );
    }
    assert_eq!(
        read_fixture_json(&generations.join("state.json"))["next_seq"],
        12
    );
}

#[cfg(unix)]
#[test]
fn retains_symlinked_installed_bytes_and_mode_in_a_detached_file() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    let bin = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let target = source.path().join("source");
    fs::write(&target, b"installed by link").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o751)).unwrap();
    symlink(&target, bin.path().join("gcode")).unwrap();

    let id = retain_outgoing(bin.path(), &["gcode"], now())
        .unwrap()
        .unwrap();
    let output = bin.path().join("generations").join(id).join("gcode");
    let metadata = output.symlink_metadata().unwrap();
    assert!(metadata.is_file());
    assert_ne!(metadata.ino(), target.metadata().unwrap().ino());
    assert_eq!(metadata.mode() & 0o777, 0o751);
    assert_eq!(fs::read(output).unwrap(), b"installed by link");
}

#[cfg(unix)]
#[test]
fn refuses_linked_lock_carrier_and_lock_file() {
    use std::os::unix::fs::symlink;

    let bin = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = bin.path();
    let lock_dir = root.join(".locks");
    symlink(outside.path(), &lock_dir).unwrap();
    assert!(GenerationLock::acquire(root).is_err());
    assert!(!outside.path().join("generations.lock").exists());

    fs::remove_file(&lock_dir).unwrap();
    fs::create_dir(&lock_dir).unwrap();
    let target = outside.path().join("target");
    fs::write(&target, b"outside").unwrap();
    symlink(&target, lock_dir.join("generations.lock")).unwrap();
    assert!(GenerationLock::acquire(root).is_err());
    assert_eq!(fs::read(target).unwrap(), b"outside");
}

#[cfg(unix)]
#[test]
fn capture_skips_linked_generations_and_keeps_external_prune_targets_intact() {
    use std::os::unix::fs::symlink;

    let bin = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = bin.path().join("generations");
    fs::create_dir(&store).unwrap();
    let manifest = outside.path().join("manifest.json");
    fs::write(&manifest, br#"{"format":1,"seq":999,"members":{}}"#).unwrap();
    symlink(outside.path(), store.join("000999-20291231T000000Z")).unwrap();
    symlink(outside.path(), store.join(".incomplete-capture")).unwrap();
    install_fixture(bin.path(), "gcode", b"installed");

    assert_eq!(
        retain_outgoing(bin.path(), &["gcode"], now())
            .unwrap()
            .as_deref(),
        Some("000001-20300101T000000Z")
    );
    assert!(manifest.is_file());
}

#[test]
fn list_generations_without_a_store_lists_none() {
    let bin = tempfile::tempdir().unwrap();

    assert_eq!(super::list_generations(bin.path()).unwrap(), Vec::new());
}

#[test]
fn list_generations_reads_each_manifest_oldest_first() {
    let bin = tempfile::tempdir().unwrap();
    install_fixture(bin.path(), "gdaemon", b"first daemon");
    std::fs::write(
        bin.path().join(".gdaemon-release-identity.json"),
        json!({"version": "1.0.1", "source_identity": "synthetic source"}).to_string(),
    )
    .unwrap();
    let first = retain_outgoing(bin.path(), &["gdaemon"], now())
        .unwrap()
        .unwrap();
    install_fixture(bin.path(), "gdaemon", b"second daemon");
    let second = retain_outgoing(bin.path(), &["gdaemon"], now() + Duration::from_secs(60))
        .unwrap()
        .unwrap();

    let listed = super::list_generations(bin.path()).unwrap();

    let summary: Vec<_> = listed
        .iter()
        .map(|generation| {
            (
                generation.id.as_str(),
                generation.seq,
                generation.created_at.clone(),
                generation.members["gdaemon"]["sha256"].clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                first.as_str(),
                1,
                json!("2030-01-01T00:00:00+00:00"),
                json!(fixture_digest(b"first daemon")),
            ),
            (
                second.as_str(),
                2,
                json!("2030-01-01T00:01:00+00:00"),
                json!(fixture_digest(b"second daemon")),
            ),
        ]
    );
    assert_eq!(listed[0].members["gdaemon"]["version"], json!("1.0.1"));
}

#[cfg(unix)]
#[test]
fn list_generations_skips_a_linked_generation_directory() {
    let bin = tempfile::tempdir().unwrap();
    install_fixture(bin.path(), "gdaemon", b"kept daemon");
    let kept = retain_outgoing(bin.path(), &["gdaemon"], now())
        .unwrap()
        .unwrap();
    let store = bin.path().join("generations");
    std::os::unix::fs::symlink(store.join(&kept), store.join("000009-linked")).unwrap();

    let ids: Vec<_> = super::list_generations(bin.path())
        .unwrap()
        .into_iter()
        .map(|generation| generation.id)
        .collect();

    assert_eq!(ids, vec![kept]);
}
