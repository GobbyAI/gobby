use super::*;
use serde_json::json;

fn credential() -> SessionCredential {
    SessionCredential {
        token: "gobby-agent-v1.payload.signature".into(),
        session_id: "11111111-1111-4111-8111-111111111111".into(),
        project_id: "22222222-2222-4222-8222-222222222222".into(),
        provider_session_id: "provider-abc".into(),
    }
}

#[test]
fn extract_strips_the_credential_and_keeps_the_rest() {
    let body = json!({
        "continue": true,
        "_gobby_session_credential": {
            "token": "gobby-agent-v1.payload.signature",
            "session_id": "11111111-1111-4111-8111-111111111111",
            "project_id": "22222222-2222-4222-8222-222222222222"
        }
    })
    .to_string();

    let (stripped, found) = extract(&body);

    let found = found.expect("credential is extracted");
    assert_eq!(found.token, "gobby-agent-v1.payload.signature");
    assert_eq!(found.session_id, "11111111-1111-4111-8111-111111111111");
    let rest: serde_json::Value = serde_json::from_str(&stripped).unwrap();
    assert_eq!(rest, json!({"continue": true}));
}

#[test]
fn extract_leaves_a_body_without_credential_untouched() {
    let body = r#"{"continue":true}"#;

    let (stripped, found) = extract(body);

    assert!(found.is_none());
    assert_eq!(stripped, body);
    assert!(matches!(stripped, Cow::Borrowed(_)));
}

#[test]
fn cli_pid_key_names_the_golden_record_file() {
    assert_eq!(cli_pid_key(4242), "cli-pid:4242");
    assert_eq!(
        record_path(Path::new("/home"), &cli_pid_key(4242))
            .file_name()
            .and_then(|name| name.to_str()),
        Some("d94d9bec-bb52-5978-b9f8-1c9d4c49d457.json")
    );
}

#[test]
fn store_then_load_round_trips_under_each_key() {
    let home = tempfile::tempdir().unwrap();
    let keys = vec![provider_key("provider-abc"), cli_pid_key(4242)];

    store(home.path(), &keys, &credential()).unwrap();

    for key in &keys {
        assert_eq!(load(home.path(), key), Some(credential()), "key {key}");
    }
}

#[cfg(unix)]
#[test]
fn records_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let key = provider_key("provider-abc");
    store(home.path(), std::slice::from_ref(&key), &credential()).unwrap();

    let mode = std::fs::metadata(record_path(home.path(), &key))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn provider_binding_refuses_a_different_provider_session() {
    let home = tempfile::tempdir().unwrap();
    store(home.path(), &[provider_key("provider-abc")], &credential()).unwrap();

    assert_eq!(
        bound_for_provider(home.path(), "provider-abc"),
        Some(credential())
    );
    assert!(bound_for_provider(home.path(), "provider-other").is_none());
}

#[test]
fn blank_managed_marker_is_not_managed() {
    assert!(marker_is_set(std::ffi::OsStr::new("run-1")));
    assert!(!marker_is_set(std::ffi::OsStr::new("")));
    assert!(!marker_is_set(std::ffi::OsStr::new("   ")));
}

#[test]
fn managed_environment_is_any_spawned_run_marker() {
    assert!(!managed_environment_with(|_| false));
    assert!(managed_environment_with(|name| name == "GOBBY_AGENT_RUN_ID"));
    assert!(managed_environment_with(
        |name| name == "GOBBY_MANAGED_EXECUTION_BOOTSTRAP"
    ));
    assert!(managed_environment_with(
        |name| name == "GOBBY_AGENT_API_TOKEN"
    ));
    assert!(!managed_environment_with(|name| name == "GOBBY_SESSION_ID"));
}

#[test]
fn debug_never_prints_the_token() {
    let rendered = format!("{:?}", credential());

    assert!(!rendered.contains("gobby-agent-v1.payload.signature"));
    assert!(rendered.contains("<redacted>"));
}

/// Native cases: real `store` and `load` against real NTFS security, checked by the independent
/// SDDL and anonymous-open oracle. An unavailable fixture panics; none skip.
#[cfg(windows)]
mod windows_cases {
    use std::fs::File;
    use std::io::{ErrorKind, Write as _};
    use std::os::windows::io::OwnedHandle;

    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ADD_FILE, FILE_DELETE_CHILD, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_TRAVERSE, READ_CONTROL,
    };

    use super::*;
    use crate::files_home::windows::nt::{self, SHARE_ALL};
    use crate::session_credential::windows::open_store;
    use crate::windows_security::test_fixtures::{
        Owner, assert_owner_only, dir_with_dacl, file_with_dacl, foreign_owned_dir, held_handle,
        is_owner_only_dacl, junction, owner_and_dacl, sddl_of, set_dacl, with_group_default_owner,
    };
    use crate::windows_security::{ParentAccess, open_parent, repair_owner_only};

    const BROAD: &str = "D:P(A;;GA;;;WD)";
    const EXACT: &str = "D:P(A;;FA;;;OW)";

    fn key(name: &str) -> String {
        provider_key(name)
    }

    fn put(home: &Path, name: &str) {
        store(home, &[key(name)], &credential()).unwrap();
    }

    fn got(home: &Path, name: &str) -> bool {
        load(home, &key(name)).is_some()
    }

    fn record(home: &Path, name: &str) -> PathBuf {
        record_path(home, &key(name))
    }

    fn bytes() -> Vec<u8> {
        serde_json::to_vec(&credential()).unwrap()
    }

    fn refused(home: &Path, name: &str) -> bool {
        store(home, &[key(name)], &credential())
            .err()
            .and_then(|error| error.downcast_ref::<std::io::Error>().map(|io| io.kind()))
            == Some(ErrorKind::PermissionDenied)
    }

    fn broad_store(home: &Path) -> PathBuf {
        let dir = home.join(STORE_DIR);
        dir_with_dacl("broad store", &dir, BROAD);
        dir
    }

    /// Creates `name` through `held` (a handle granted before the store was repaired), writes a
    /// valid record into it and gives it a broad DACL.
    fn plant(held: &OwnedHandle, dir: &Path, name: &str) -> File {
        let wide = nt::entry_name(name.as_ref()).unwrap();
        let access = FILE_GENERIC_WRITE | DELETE;
        let handle = nt::open_at(
            held,
            &wide,
            access,
            SHARE_ALL,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        );
        let mut file = File::from(handle.unwrap());
        file.write_all(&bytes()).unwrap();
        set_dacl("W4 broad plant", &dir.join(name), BROAD);
        file
    }

    #[test]
    fn w1_fresh_home_is_owner_only_and_round_trips() {
        let home = tempfile::tempdir().unwrap();
        put(home.path(), "a");
        assert_owner_only(&home.path().join(STORE_DIR));
        assert_owner_only(&record(home.path(), "a"));
        assert_eq!(load(home.path(), &key("a")), Some(credential()));
    }

    #[test]
    fn w2_store_preserves_existing_records() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        broad_store(home);
        file_with_dacl("W2 exact record", &record(home, "p"), EXACT, &bytes());
        file_with_dacl("W2 broad record", &record(home, "q"), BROAD, &bytes());
        assert!(got(home, "p") && !got(home, "q"));
        put(home, "r");
        assert_owner_only(&home.join(STORE_DIR));
        assert!(got(home, "p") && !got(home, "q") && got(home, "r"));
        for name in ["p", "q"] {
            assert_eq!(
                std::fs::read(record(home, name)).unwrap(),
                bytes(),
                "{name}"
            );
        }
        put(home, "q");
        assert_owner_only(&record(home, "q"));
        assert!(got(home, "q"));
    }

    #[test]
    fn w2l_repair_leaves_an_inherited_legacy_record_untouched() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let dir = home.join(STORE_DIR);
        dir_with_dacl(
            "W2L legacy store",
            &dir,
            "D:(A;OICI;FA;;;OW)(A;OICI;FR;;;WD)",
        );
        let legacy = record(home, "l");
        std::fs::write(&legacy, bytes()).unwrap();
        let before = sddl_of(&legacy);
        assert!(
            before.contains("ID;") && !before.contains("D:P"),
            "{before}"
        );
        put(home, "r");
        assert_owner_only(&dir);
        assert_eq!(sddl_of(&legacy), before);
        assert_eq!(std::fs::read(&legacy).unwrap(), bytes());
        assert!(!got(home, "l"));
        put(home, "l");
        assert_owner_only(&legacy);
        assert!(got(home, "l"));
    }

    #[test]
    fn w3_interrupted_repair_never_activates_a_record() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let dir = broad_store(home);
        file_with_dacl("W3 broad record", &record(home, "q"), BROAD, &bytes());
        let parent = open_parent(home, ParentAccess::Create).unwrap();
        let admitted = open_store(&parent).unwrap();
        repair_owner_only(&admitted).unwrap();
        drop((admitted, parent));
        assert_owner_only(&dir);
        assert!(!got(home, "q"));
        put(home, "s");
        put(home, "s");
        assert_owner_only(&dir);
        assert_owner_only(&record(home, "s"));
        assert!(got(home, "s") && !got(home, "q"));
    }

    #[test]
    fn w4_previously_granted_access_cannot_plant_or_swap_a_record() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let dir = broad_store(home);
        let access = FILE_ADD_FILE | FILE_DELETE_CHILD | FILE_LIST_DIRECTORY;
        let held = held_handle("W4 held store", &dir, access);
        put(home, "a");
        drop(plant(&held, &dir, &record_name(&key("b"))));
        assert!(!got(home, "b"));
        let swap = plant(&held, &dir, ".swap");
        let target = nt::entry_name(record_name(&key("a")).as_ref()).unwrap();
        nt::rename(&swap, Some(&held), &target, true).unwrap();
        drop(swap);
        assert!(!got(home, "a"));
    }

    #[test]
    fn w5_an_open_writer_makes_the_record_unavailable() {
        let home = tempfile::tempdir().unwrap();
        put(home.path(), "a");
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(record(home.path(), "a"))
            .unwrap();
        assert!(!got(home.path(), "a"));
        drop(writer);
        assert!(got(home.path(), "a"));
    }

    #[test]
    fn w6_a_junction_store_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let target = home.join("target");
        std::fs::create_dir(&target).unwrap();
        junction("W6 junction", &home.join(STORE_DIR), &target);
        assert!(refused(home, "a"));
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        assert!(!got(home, "a"));
    }

    #[test]
    fn w7_a_foreign_owned_store_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        foreign_owned_dir("W7 foreign store", &home.join(STORE_DIR));
        assert!(refused(home, "a"));
        assert!(!record(home, "a").exists());
        assert!(!got(home, "a"));
    }

    #[test]
    fn w8_load_needs_only_read_access_to_home() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        put(home, "a");
        let original = sddl_of(home);
        // Read, traverse and attributes, plus WRITE_DAC so the owner can restore the DACL: an OW
        // entry replaces the owner's implicit WRITE_DAC.
        set_dacl("W8 read-only home", home, "D:P(A;OICI;0x1600a9;;;OW)");
        let loaded = got(home, "a");
        set_dacl("W8 restore home", home, &original);
        assert!(loaded);
    }

    #[test]
    fn w9_replacement_leaves_no_temp_entry() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        put(home, "a");
        put(home, "a");
        let names: Vec<String> = std::fs::read_dir(home.join(STORE_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );
        assert_owner_only(&record(home, "a"));
    }

    #[test]
    fn w10_a_group_default_owner_never_owns_the_store_or_a_record() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        with_group_default_owner("W10 default owner", || (put(home, "a"), put(home, "a")));
        assert_owner_only(&home.join(STORE_DIR));
        assert_owner_only(&record(home, "a"));
        assert_eq!(load(home, &key("a")), Some(credential()));
        let group = record(home, "g");
        file_with_dacl("W10 G", &group, &format!("O:BA{EXACT}"), &bytes());
        let (owner, dacl) = owner_and_dacl("W10 G", &group);
        assert!(owner == Owner::Administrators && is_owner_only_dacl(&dacl));
        // Row G, well-formed, passes the open `load` makes: only the owner check refuses it.
        let parent = open_parent(home, ParentAccess::Read).unwrap();
        let store = nt::open_at(
            &parent,
            &nt::entry_name(STORE_DIR.as_ref()).unwrap(),
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | READ_CONTROL,
            SHARE_ALL,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        );
        let opened = nt::open_at(
            &store.unwrap(),
            &nt::entry_name(record_name(&key("g")).as_ref()).unwrap(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        );
        let info = nt::info(&opened.unwrap()).unwrap();
        assert!(!info.is_reparse() && !info.is_directory() && info.links == 1);
        assert!(!got(home, "g"));
    }
}
