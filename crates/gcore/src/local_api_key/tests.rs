//! Adoption against a run database on the isolated test hub, over a bootstrap in a temp dir.
//! Each test asserts the bootstrap it writes is under its temp dir, never the real home.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_yaml::{Mapping, Value};
use uuid::Uuid;

use super::{
    AdoptionOutcome, adopt_local_api_key, publish_bootstrap_expecting, publish_bootstrap_locked,
};
use crate::api_key_format::parse;
use crate::bootstrap::{parse_files_home_view, parse_hub_database_bootstrap};
use crate::durable_file::{FileLock, exclusive_file_lock};
use crate::postgres::connect_readwrite_without_grant;
use crate::schema::SchemaRunner;
use crate::test_log::Captured;

const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const USER: &str = "31000000-0000-4000-8000-000000000001";
/// A bootstrap key the hub has no row for: the first shared vector of api_key_format.
const SEEDED_KEY: &str = "gobby_00000000000000000000000000000000000000000002CZclj";
const ABSENT_KEY_ID: &str = "6f1d2c3b-4a5e-4f60-8b71-9c2d3e4f5a6b";
const FIXTURE_DATABASE_URL: &str = "postgresql://fixture@127.0.0.1:60892/fixture";
const OTHER_DATABASE_URL: &str = "postgresql://fixture@127.0.0.1:60892/other";
const PENDING_PASSWORD: &str = "pending-sentinel-5e2a";
const PREVIOUS_PASSWORD: &str = "previous-sentinel-8c4d";
const SENTINEL_PASSWORD: &str = "sentinel-pass-91ab";
const CREDENTIAL_STATE_CHANGED: &str = "credential state changed; reread bootstrap before writing; \
     run `gobby datastores rotate-password postgres` to resume pending rotation";
const INVALID_BOOTSTRAP: &str = "bootstrap.yaml is not a valid Gobby bootstrap; run gobby install";

/// Runs `f` and returns what any thread of this process logged while it ran,
/// at any level, as `LEVEL: message`. Every check on these lines is that a
/// line is absent, so a record from a thread the adoption starts still counts.
fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    let (result, records) = crate::test_log::capture_process(f);
    (result, records.iter().map(Captured::line).collect())
}

/// A run database with the schema applied, the sole user and this machine, plus a temp dir.
struct Fixture {
    client: postgres::Client,
    temp: tempfile::TempDir,
    _run: RunDatabase,
}

fn fixture() -> Option<Fixture> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("start a run database");
    let mut client =
        connect_readwrite_without_grant(run.url()).expect("connect to the run database");
    SchemaRunner::new(&mut client, "public")
        .map(|runner| {
            runner.with_catalog_lock_wait(
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
        })
        .and_then(|mut runner| runner.apply())
        .expect("apply the schema");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1, 'fixture@example.test', 'Fixture', 'fixture')",
            &[&uuid(USER)],
        )
        .expect("insert the sole user");
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id, ref) VALUES ($1, $2, 0)",
            &[&uuid(MACHINE), &uuid(USER)],
        )
        .expect("insert this machine");
    let temp = tempfile::tempdir().expect("temp dir");
    fs::create_dir(temp.path().join("files")).expect("create files_home");
    Some(Fixture {
        client,
        temp,
        _run: run,
    })
}

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture id parses")
}

fn text(value: &str) -> Value {
    Value::String(value.to_owned())
}

fn set(mapping: &mut Mapping, key: &str, value: Value) {
    mapping.insert(text(key), value);
}

fn string_at<'a>(mapping: &'a Mapping, key: &str) -> Option<&'a str> {
    mapping.get(key).and_then(Value::as_str)
}

impl Fixture {
    fn bootstrap(&self) -> PathBuf {
        let path = self.temp.path().join("bootstrap.yaml");
        assert!(
            path.starts_with(self.temp.path()),
            "the bootstrap is under the temp dir"
        );
        path
    }

    fn files_home(&self) -> String {
        self.temp.path().join("files").display().to_string()
    }

    /// A local bootstrap with keys adoption must keep.
    fn local_mapping(&self) -> Mapping {
        let mut mapping = Mapping::new();
        set(&mut mapping, "datastore_mode", text("local"));
        set(&mut mapping, "files_home", text(&self.files_home()));
        set(&mut mapping, "database_url", text(FIXTURE_DATABASE_URL));
        set(&mut mapping, "bind_host", text("127.0.0.1"));
        set(&mut mapping, "daemon_port", Value::Number(61234.into()));
        set(&mut mapping, "fixture_note", text("kept by adoption"));
        mapping
    }

    fn write(&self, mapping: &Mapping, mode: u32) -> Vec<u8> {
        let path = self.bootstrap();
        let bytes = serde_yaml::to_string(mapping).expect("serialize the fixture");
        fs::write(&path, &bytes).expect("write the fixture bootstrap");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod the bootstrap");
        bytes.into_bytes()
    }

    fn read_mapping(&self) -> Option<Mapping> {
        let bytes = fs::read(self.bootstrap()).ok()?;
        serde_yaml::from_slice(&bytes).ok()
    }

    fn key_count(&mut self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM api_keys", &[])
            .expect("count api_keys")
            .get(0)
    }

    /// Adoption on the canonical bootstrap, which never takes the legacy skip.
    fn adopt(&mut self) -> Result<(), super::AdoptionError> {
        let path = self.bootstrap();
        adopt_local_api_key(&mut self.client, MACHINE, &path).map(|outcome| {
            assert_eq!(
                outcome,
                AdoptionOutcome::Settled,
                "the canonical path is adopted"
            );
        })
    }
}

/// Fails unless both bootstrap parsers accept `mapping`, so adoption can publish it.
fn assert_adoptable(mapping: &Mapping) {
    let yaml = serde_yaml::to_string(mapping).expect("serialize the fixture");
    let parsed = parse_hub_database_bootstrap(&yaml);
    assert!(
        matches!(parsed, Ok(Some(_))),
        "the hub parser accepts the fixture: {parsed:?}"
    );
    let view = parse_files_home_view(&yaml);
    assert!(
        view.is_ok(),
        "the files_home parser accepts the fixture: {view:?}"
    );
}

/// Whether `text` holds anything that parses as an API key.
fn contains_api_key(text: &str) -> bool {
    text.match_indices("gobby_")
        .any(|(start, _)| text.get(start..start + 55).and_then(parse).is_some())
}

#[test]
fn legacy_path_is_skipped_with_pythons_warning() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let legacy = fixture.temp.path().join("config.yaml");
    assert!(
        legacy.starts_with(fixture.temp.path()),
        "the legacy file is under the temp dir"
    );
    fs::write(&legacy, b"datastore_mode: local\n").expect("write the legacy config");

    let (result, logs) =
        capture_logs(|| adopt_local_api_key(&mut fixture.client, MACHINE, &legacy));

    // The skip is returned for the caller's logger to warn, and gcore logs nothing.
    let Ok(AdoptionOutcome::LegacySkipped(skip)) = result else {
        panic!("the legacy config is skipped: {result:?}");
    };
    let warning = skip.to_string();
    let prefix = format!(
        "Skipping local API key adoption: {} is a legacy config with no sibling \
         bootstrap.yaml; run `gobby install` to migrate to ",
        legacy.display()
    );
    assert!(
        warning.starts_with(&prefix) && warning.ends_with("bootstrap.yaml"),
        "the skip carries Python's warning: {warning}"
    );
    assert!(
        logs.iter().all(|line| !line.contains("Skipping")),
        "gcore does not log the skip itself: {logs:?}"
    );
    assert_eq!(
        fs::read(&legacy).ok().as_deref(),
        Some(&b"datastore_mode: local\n"[..])
    );
    assert!(
        !fixture.bootstrap().exists(),
        "no bootstrap.yaml is written"
    );
    assert_eq!(fixture.key_count(), 0);
}

#[test]
fn remote_mode_is_skipped() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let mut remote = Mapping::new();
    set(&mut remote, "datastore_mode", text("remote"));
    set(
        &mut remote,
        "hub_daemon_url",
        text("https://hub.example.test:60887"),
    );
    let original = fixture.write(&remote, 0o600);

    let result = fixture.adopt();

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        fs::read(fixture.bootstrap()).ok(),
        Some(original),
        "the file is byte-identical"
    );
    assert_eq!(fixture.key_count(), 0, "no row is written");
}

#[test]
fn rewrite_keeps_other_keys_and_mode_0600() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let seeded = fixture.local_mapping();
    assert_adoptable(&seeded);
    fixture.write(&seeded, 0o644);

    let result = fixture.adopt();

    assert!(result.is_ok(), "{result:?}");
    let rewritten = fixture.read_mapping().unwrap_or_default();
    assert!(
        string_at(&rewritten, "api_key").and_then(parse).is_some(),
        "adoption minted a key: {rewritten:?}"
    );
    for (key, value) in &seeded {
        assert_eq!(rewritten.get(key), Some(value), "{key:?} keeps its value");
    }
    let mode = fs::metadata(fixture.bootstrap())
        .ok()
        .map(|metadata| metadata.permissions().mode() & 0o777);
    assert_eq!(mode, Some(0o600), "the rewritten file is 0600");
}

#[test]
fn local_mode_drops_hub_daemon_url_and_keeps_files_home() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let mut seeded = fixture.local_mapping();
    assert_adoptable(&seeded);
    set(
        &mut seeded,
        "hub_daemon_url",
        text("https://hub.example.test:60887"),
    );
    fixture.write(&seeded, 0o600);

    let result = fixture.adopt();

    assert!(result.is_ok(), "{result:?}");
    let rewritten = fixture.read_mapping().unwrap_or_default();
    assert_eq!(
        rewritten.get("hub_daemon_url"),
        None,
        "local mode drops hub_daemon_url: {rewritten:?}"
    );
    assert_eq!(
        string_at(&rewritten, "files_home"),
        Some(fixture.files_home().as_str())
    );
}

#[test]
fn credential_state_change_is_refused_with_pythons_text() {
    let Some(fixture) = fixture() else {
        return;
    };
    let on_disk = fixture.local_mapping();
    let original = fixture.write(&on_disk, 0o600);
    let mut changed = on_disk.clone();
    set(&mut changed, "database_url", text(OTHER_DATABASE_URL));
    let path = fixture.bootstrap();
    let lock = exclusive_file_lock(&path);
    assert!(lock.is_ok(), "{lock:?}");

    let published = publish_bootstrap_locked(&path, &changed);

    assert_eq!(
        published.map_err(|error| error.to_string()),
        Err(CREDENTIAL_STATE_CHANGED.to_owned())
    );
    assert_eq!(
        fs::read(&path).ok(),
        Some(original),
        "the file is unchanged"
    );
}

#[test]
fn a_publication_needs_the_expected_credentials() {
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("bootstrap.yaml");
    let files_home = home.path().join("files");
    let mut first = Mapping::new();
    set(&mut first, "database_url", text(FIXTURE_DATABASE_URL));
    set(&mut first, "hub_backend", text("postgres"));
    set(
        &mut first,
        "files_home",
        text(files_home.to_str().expect("a UTF-8 path")),
    );
    let write = |mapping: &Mapping| {
        let yaml = serde_yaml::to_string(mapping).expect("YAML");
        fs::write(&path, &yaml).expect("bootstrap");
        yaml.into_bytes()
    };
    let lock = exclusive_file_lock(&path).expect("lock");
    let mut next = first.clone();
    set(&mut next, "database_url", text(OTHER_DATABASE_URL));

    // The expected credentials are on disk: the new ones replace them, private to the owner.
    write(&first);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("mode");
    publish_bootstrap_expecting(&lock, &path, &next, &first).expect("a publication");
    let written: Mapping =
        serde_yaml::from_slice(&fs::read(&path).expect("bootstrap")).expect("YAML");
    assert_eq!(
        string_at(&written, "database_url"),
        Some(OTHER_DATABASE_URL)
    );
    let mode = fs::metadata(&path).expect("bootstrap").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // Another writer changed the URL, or began a rotation, after the caller's first read.
    let mut moved = first.clone();
    set(
        &mut moved,
        "database_url",
        text("postgresql://fixture@127.0.0.1:60892/moved"),
    );
    let mut rotating = first.clone();
    set(
        &mut rotating,
        "credential_rotation",
        rotation(&[
            ("role", "fixture"),
            ("pending_password", PENDING_PASSWORD),
            ("previous_password", PREVIOUS_PASSWORD),
        ]),
    );
    for changed in [moved, rotating] {
        let original = write(&changed);
        let refused = publish_bootstrap_expecting(&lock, &path, &next, &first);
        assert_eq!(
            refused.map_err(|error| error.to_string()),
            Err(CREDENTIAL_STATE_CHANGED.to_owned())
        );
        assert_eq!(fs::read(&path).expect("bootstrap"), original);
    }

    // A file that is gone holds no expected credentials.
    fs::remove_file(&path).expect("remove");
    let refused = publish_bootstrap_expecting(&lock, &path, &next, &first);
    assert_eq!(
        refused.map_err(|error| error.to_string()),
        Err(CREDENTIAL_STATE_CHANGED.to_owned())
    );
    assert!(!path.exists(), "a refusal made the file");
}

#[test]
fn a_publication_needs_its_own_lock_and_a_regular_file() {
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("bootstrap.yaml");
    let mut mapping = Mapping::new();
    set(&mut mapping, "database_url", text(FIXTURE_DATABASE_URL));
    set(&mut mapping, "hub_backend", text("postgres"));
    let files_home = home.path().join("files");
    set(
        &mut mapping,
        "files_home",
        text(files_home.to_str().expect("a UTF-8 path")),
    );
    let publish = |lock: &FileLock| {
        publish_bootstrap_expecting(lock, &path, &mapping, &mapping)
            .map_err(|error| error.to_string())
    };

    // The file is no YAML, so an answer about its text would show that it was read.
    fs::write(&path, "[").expect("bootstrap");
    let other = exclusive_file_lock(&home.path().join("other.yaml")).expect("lock");
    let unnamed = FileLock::from_locked(fs::File::open(&path).expect("bootstrap"));
    for lock in [other, unnamed] {
        assert_eq!(
            publish(&lock),
            Err("the lock is not the lock of this bootstrap.yaml".to_owned())
        );
        assert_eq!(fs::read(&path).expect("bootstrap"), b"[");
    }

    let lock = exclusive_file_lock(&path).expect("lock");
    let irregular = Err("bootstrap.yaml must be a regular file".to_owned());
    fs::remove_file(&path).expect("remove");
    let target = home.path().join("target.yaml");
    let original = serde_yaml::to_string(&mapping).expect("YAML");
    fs::write(&target, &original).expect("target");
    std::os::unix::fs::symlink(&target, &path).expect("symlink");
    assert_eq!(publish(&lock), irregular);
    assert_eq!(fs::read_link(&path).expect("the link"), target);
    assert_eq!(fs::read_to_string(&target).expect("target"), original);

    fs::remove_file(&path).expect("remove");
    fs::create_dir(&path).expect("directory");
    assert_eq!(publish(&lock), irregular);
    assert!(path.is_dir());
}

#[test]
fn absent_datastore_mode_is_local() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let mut seeded = fixture.local_mapping();
    seeded.remove("datastore_mode");
    assert_adoptable(&seeded);
    fixture.write(&seeded, 0o600);

    let result = fixture.adopt();

    assert!(result.is_ok(), "{result:?}");
    let rewritten = fixture.read_mapping().unwrap_or_default();
    assert!(
        string_at(&rewritten, "api_key").and_then(parse).is_some(),
        "a bootstrap without datastore_mode is adopted: {rewritten:?}"
    );
}

fn rotation(entries: &[(&str, &str)]) -> Value {
    let mut mapping = Mapping::new();
    for (key, value) in entries {
        set(&mut mapping, key, text(value));
    }
    Value::Mapping(mapping)
}

#[test]
fn pending_rotation_is_validated_and_preserved() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let well_formed = rotation(&[
        ("role", "gobby_fixture_role"),
        ("pending_password", PENDING_PASSWORD),
        ("previous_password", PREVIOUS_PASSWORD),
    ]);
    let mut seeded = fixture.local_mapping();
    set(&mut seeded, "credential_rotation", well_formed.clone());
    assert_adoptable(&seeded);
    fixture.write(&seeded, 0o600);

    let result = fixture.adopt();

    assert!(result.is_ok(), "{result:?}");
    let rewritten = fixture.read_mapping().unwrap_or_default();
    assert!(
        string_at(&rewritten, "api_key").and_then(parse).is_some(),
        "adoption minted a key: {rewritten:?}"
    );
    assert_eq!(rewritten.get("credential_rotation"), Some(&well_formed));

    let refused = [
        (
            text("not-a-mapping"),
            "credential_rotation must be a mapping",
        ),
        (
            rotation(&[
                ("pending_password", PENDING_PASSWORD),
                ("previous_password", PREVIOUS_PASSWORD),
            ]),
            "credential_rotation.role must be a non-empty string",
        ),
        (
            rotation(&[
                ("role", "gobby_fixture_role"),
                ("previous_password", PREVIOUS_PASSWORD),
            ]),
            "credential_rotation.pending_password must be a non-empty string",
        ),
        (
            rotation(&[
                ("role", "gobby_fixture_role"),
                ("pending_password", PENDING_PASSWORD),
            ]),
            "credential_rotation.previous_password must be a non-empty string",
        ),
        (
            rotation(&[
                ("role", ""),
                ("pending_password", PENDING_PASSWORD),
                ("previous_password", PREVIOUS_PASSWORD),
            ]),
            "credential_rotation.role must be a non-empty string",
        ),
    ];
    for (value, expected) in refused {
        let mut bad = fixture.local_mapping();
        set(&mut bad, "credential_rotation", value);
        let original = fixture.write(&bad, 0o600);

        let message = fixture.adopt().map_err(|error| error.to_string());

        assert_eq!(message, Err(expected.to_owned()));
        assert_eq!(
            fs::read(fixture.bootstrap()).ok(),
            Some(original),
            "{expected}"
        );
        let shown = message.unwrap_err();
        assert!(
            !shown.contains(PENDING_PASSWORD) && !shown.contains(PREVIOUS_PASSWORD),
            "{shown}"
        );
    }
}

#[test]
fn plaintext_never_in_error_or_debug() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let mut seeded = fixture.local_mapping();
    set(&mut seeded, "api_key", text(SEEDED_KEY));
    set(&mut seeded, "api_key_id", text(ABSENT_KEY_ID));
    assert_adoptable(&seeded);
    fixture.write(&seeded, 0o600);

    let (adopted, adopted_logs) = capture_logs(|| fixture.adopt());

    let rewritten = fixture.read_mapping().unwrap_or_default();
    let minted = string_at(&rewritten, "api_key")
        .unwrap_or_default()
        .to_owned();
    assert!(
        parse(&minted).is_some() && minted != SEEDED_KEY,
        "adoption minted a new key: {rewritten:?}"
    );

    // A second adoption that mints again and fails to publish: no api_key_id, read-only dir.
    let mut unnamed = fixture.local_mapping();
    unnamed.remove("fixture_note");
    assert_adoptable(&unnamed);
    fixture.write(&unnamed, 0o600);
    let directory = fixture.temp.path().to_owned();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
    let (failed, failed_logs) = capture_logs(|| fixture.adopt());
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

    assert!(
        failed.is_err(),
        "a publish into a read-only dir fails: {failed:?}"
    );
    let mut shown = vec![format!("{adopted:?}"), format!("{failed:?}")];
    if let Err(error) = &failed {
        shown.push(error.to_string());
    }
    shown.extend(adopted_logs);
    shown.extend(failed_logs);
    for line in &shown {
        assert!(
            !line.contains(&minted),
            "the minted key is not shown: {line}"
        );
        assert!(!contains_api_key(line), "no key is shown: {line}");
    }
}

#[test]
fn malformed_bootstrap_error_is_fixed_text() {
    let Some(mut fixture) = fixture() else {
        return;
    };
    let mut seeded = fixture.local_mapping();
    let sentinel_url = format!("postgresql://u:{SENTINEL_PASSWORD}@h/db");
    set(&mut seeded, "database_url", text(&sentinel_url));
    set(&mut seeded, "hub_cert", Value::Number(5.into()));
    let yaml = serde_yaml::to_string(&seeded).expect("serialize the fixture");
    assert!(
        parse_hub_database_bootstrap(&yaml).is_err(),
        "the hub parser refuses an integer hub_cert"
    );
    fixture.write(&seeded, 0o600);

    let (result, logs) = capture_logs(|| fixture.adopt());

    assert_eq!(
        result.as_ref().map_err(ToString::to_string),
        Err(INVALID_BOOTSTRAP.to_owned()),
        "a parser refusal shows the fixed text"
    );
    let debug = format!("{result:?}");
    assert!(!debug.contains(SENTINEL_PASSWORD), "{debug}");
    for line in &logs {
        assert!(!line.contains(SENTINEL_PASSWORD), "{line}");
    }
}

#[test]
fn contains_api_key_finds_a_key_in_text() {
    assert!(contains_api_key(&format!("prefix {SEEDED_KEY} suffix")));
    assert!(!contains_api_key("gobby_ is not a key"));
}
