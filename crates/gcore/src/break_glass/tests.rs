//! Port of Python's break-glass boundary (`src/gobby/utils/break_glass.py`) with the plan's
//! amendments: publish-then-validate by descriptor (E7), owner-only means `mode & 0o077 == 0`
//! (F4), a 4 KiB bound (D124 (3)), and a start that refuses on any failure (A11).

use super::*;

/// 43 characters of the base64url alphabet, the shape of Python's `token_urlsafe(32)`.
const VALID: &str = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdE";

fn home() -> tempfile::TempDir {
    tempfile::tempdir().expect("temporary home")
}

fn refusal_text(path: &Path) -> String {
    format!(
        "Invalid break-glass credential at {}; remove the damaged file and restart to recreate it.",
        path.display()
    )
}

#[test]
fn break_glass_constant_time_eq_compares_whole_strings() {
    assert_eq!(VALID.len(), 43);
    assert!(constant_time_eq(b"", b""));
    assert!(constant_time_eq(VALID.as_bytes(), VALID.as_bytes()));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"ab"));
    assert!(!constant_time_eq(b"ab", b"abc"));
    assert!(!constant_time_eq(b"", b"a"));
    assert!(!constant_time_eq(b"abc\0", b"abc"));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::sync::mpsc;
    use std::time::Duration;

    fn write_credential(path: &Path, content: &str, mode: u32) {
        fs::write(path, content).expect("write credential");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod credential");
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).expect("metadata").mode() & 0o7777
    }

    fn own_uid(home: &Path) -> u32 {
        fs::metadata(home).expect("home metadata").uid()
    }

    fn assert_refused(home: &Path) {
        let outcome = ensure_credential(home).map_err(|error| (error.kind(), error.to_string()));
        assert_eq!(
            outcome,
            Err((io::ErrorKind::InvalidData, refusal_text(&path(home)))),
            "the start must refuse"
        );
    }

    #[test]
    fn break_glass_ensure_writes_owner_only_url_safe_credential() {
        let home = home();
        assert_eq!(path(home.path()), home.path().join("break_glass"));
        assert_eq!(
            staging_path(home.path()),
            home.path().join(".break_glass-staging")
        );
        assert_eq!(HEADER, "x-gobby-break-glass");

        ensure_credential(home.path()).expect("credential published");
        let credential = path(home.path());
        assert!(credential.exists(), "the credential file is published");
        assert_eq!(mode_of(&credential), 0o600);
        let content = fs::read_to_string(&credential).expect("read credential");
        assert_eq!(
            content.len(),
            43,
            "token_urlsafe(32) is 43 characters: {content:?}"
        );
        assert!(
            content
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "base64url without padding: {content:?}"
        );
        assert!(matches(&credential, &content));

        let staging = staging_path(home.path());
        assert_eq!(mode_of(&staging), 0o700);
        let leftovers: Vec<_> = fs::read_dir(&staging).expect("staging listing").collect();
        assert!(
            leftovers.is_empty(),
            "the staged temp file is removed: {leftovers:?}"
        );
    }

    #[test]
    fn break_glass_ensure_never_overwrites_and_draws_fresh_randomness() {
        let first = home();
        let second = home();
        ensure_credential(first.path()).expect("first home");
        ensure_credential(second.path()).expect("second home");
        let one = fs::read_to_string(path(first.path()));
        let two = fs::read_to_string(path(second.path()));
        assert!(one.is_ok() && two.is_ok(), "both credentials are published");
        let (one, two) = (one.unwrap_or_default(), two.unwrap_or_default());
        assert_ne!(one, two, "each credential comes from fresh OS randomness");

        ensure_credential(first.path()).expect("an existing credential is kept");
        assert_eq!(
            fs::read_to_string(path(first.path())).unwrap_or_default(),
            one
        );
    }

    #[test]
    fn break_glass_ensure_keeps_an_existing_valid_credential() {
        let home = home();
        let credential = path(home.path());
        write_credential(&credential, VALID, 0o600);
        ensure_credential(home.path()).expect("a valid credential passes");
        assert_eq!(fs::read_to_string(&credential).expect("read"), VALID);
        assert!(matches(&credential, VALID));
    }

    #[test]
    fn break_glass_credential_reads_what_matches_accepts_and_nothing_else() {
        let home = home();
        let file = path(home.path());
        write_credential(&file, &format!("{VALID}\n"), 0o600);
        assert_eq!(credential(&file).as_deref(), Some(VALID));
        assert!(matches(&file, VALID));
        for (content, mode) in [(VALID, 0o640), ("", 0o600), (" \n", 0o600)] {
            fs::remove_file(&file).expect("remove the credential");
            write_credential(&file, content, mode);
            assert_eq!(credential(&file), None, "{content:?} at {mode:o}");
            assert!(!matches(&file, content.trim()));
        }
        fs::remove_file(&file).expect("remove the credential");
        assert_eq!(credential(&file), None, "no file");
        let other = home.path().join("other");
        write_credential(&other, VALID, 0o600);
        symlink(&other, &file).expect("link the credential");
        assert_eq!(credential(&file), None, "a symlink is not followed");
    }

    #[test]
    fn break_glass_ensure_accepts_an_owner_only_0400_credential() {
        let home = home();
        let credential = path(home.path());
        write_credential(&credential, VALID, 0o400);
        ensure_credential(home.path()).expect("0400 is owner-only (F4)");
        assert_eq!(
            mode_of(&credential),
            0o400,
            "the mode is left as the operator set it"
        );
        assert!(matches(&credential, VALID));
    }

    #[test]
    fn break_glass_ensure_accepts_trailing_whitespace_up_to_the_bound() {
        let home = home();
        let credential = path(home.path());
        let padded = format!("{VALID}\n{}", " ".repeat(4096 - VALID.len() - 1));
        assert_eq!(padded.len(), 4096);
        write_credential(&credential, &padded, 0o600);
        ensure_credential(home.path()).expect("a stripped credential at 4 KiB passes");
        assert!(matches(&credential, VALID));
    }

    #[test]
    fn break_glass_ensure_refuses_group_or_world_access_without_repair() {
        for mode in [0o640, 0o604, 0o620, 0o660] {
            let home = home();
            let credential = path(home.path());
            write_credential(&credential, VALID, mode);
            assert_refused(home.path());
            assert_eq!(
                mode_of(&credential),
                mode,
                "the credential is never chmodded in place"
            );
        }
    }

    #[test]
    fn break_glass_ensure_refuses_a_symlinked_credential() {
        let home = home();
        let target = home.path().join("elsewhere");
        write_credential(&target, VALID, 0o600);
        symlink(&target, path(home.path())).expect("symlink");
        assert_refused(home.path());
    }

    #[test]
    fn break_glass_ensure_refuses_a_fifo_without_blocking() {
        let home = home();
        let credential = path(home.path());
        let name =
            std::ffi::CString::new(credential.as_os_str().as_encoded_bytes()).expect("fifo path");
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo");
        let root = home.path().to_path_buf();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(ensure_credential(&root).map_err(|error| error.to_string()));
        });
        let outcome = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("a FIFO credential never blocks the start");
        assert_eq!(outcome, Err(refusal_text(&credential)));
    }

    #[test]
    fn break_glass_ensure_refuses_an_oversized_credential() {
        let home = home();
        let credential = path(home.path());
        let padded = format!("{VALID}{}", " ".repeat(4097 - VALID.len()));
        assert_eq!(padded.len(), 4097);
        write_credential(&credential, &padded, 0o600);
        assert_refused(home.path());
        assert!(!matches(&credential, VALID));
    }

    #[test]
    fn break_glass_ensure_refuses_damaged_content() {
        let short = &VALID[..42];
        let foreign = format!("{}+", &VALID[..42]);
        let long = format!("{VALID}A");
        for content in ["", short, foreign.as_str(), long.as_str(), "\u{e9}\u{e9}"] {
            let home = home();
            write_credential(&path(home.path()), content, 0o600);
            assert_refused(home.path());
        }
        let home = home();
        fs::write(path(home.path()), [0xff_u8; 43]).expect("write bytes");
        fs::set_permissions(path(home.path()), fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_refused(home.path());
    }

    #[test]
    fn break_glass_ensure_refuses_a_directory_credential() {
        let home = home();
        fs::create_dir(path(home.path())).expect("directory in place");
        assert_refused(home.path());
    }

    #[test]
    fn break_glass_ensure_refuses_a_staging_directory_that_is_not_owner_only() {
        let home = home();
        let staging = staging_path(home.path());
        fs::create_dir(&staging).expect("staging");
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o750)).expect("chmod");
        let outcome =
            ensure_credential(home.path()).map_err(|error| (error.kind(), error.to_string()));
        assert_eq!(
            outcome,
            Err((
                io::ErrorKind::PermissionDenied,
                format!(
                    "Break-glass staging directory must be owner-only: {}",
                    staging.display()
                )
            )),
            "a shared staging dir refuses"
        );
        assert!(!path(home.path()).exists(), "nothing is published");
    }

    #[test]
    fn break_glass_ensure_refuses_a_symlinked_staging_directory() {
        let home = home();
        let real = home.path().join("real-staging");
        fs::create_dir(&real).expect("real staging");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).expect("chmod");
        symlink(&real, staging_path(home.path())).expect("symlink");
        assert!(
            ensure_credential(home.path()).is_err(),
            "a symlinked staging dir refuses"
        );
        assert!(!path(home.path()).exists(), "nothing is published");
    }

    #[test]
    fn break_glass_matches_only_the_presented_credential() {
        let home = home();
        let credential = path(home.path());
        write_credential(&credential, &format!("{VALID}\n"), 0o600);
        assert!(matches(&credential, VALID));
        assert!(!matches(&credential, &VALID[..42]));
        assert!(!matches(&credential, &format!("{VALID}x")));
        assert!(!matches(&credential, &format!(" {VALID}")));
        assert!(!matches(&credential, ""));
    }

    #[test]
    fn break_glass_matches_refuses_unsafe_or_missing_files() {
        let home = home();
        let credential = path(home.path());
        write_credential(&credential, VALID, 0o600);
        assert!(matches(&credential, VALID), "positive control");

        fs::set_permissions(&credential, fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(!matches(&credential, VALID), "group- or world-readable");

        let link = home.path().join("link");
        fs::set_permissions(&credential, fs::Permissions::from_mode(0o600)).expect("chmod");
        symlink(&credential, &link).expect("symlink");
        assert!(!matches(&link, VALID), "a symlink is never followed");

        assert!(!matches(&home.path().join("missing"), VALID));
        assert!(!matches(home.path(), VALID), "a directory");

        let empty = home.path().join("empty");
        write_credential(&empty, "", 0o600);
        assert!(!matches(&empty, ""), "an empty credential matches nothing");
        let blank = home.path().join("blank");
        write_credential(&blank, " \n", 0o600);
        assert!(!matches(&blank, ""), "a blank credential matches nothing");
    }

    #[test]
    fn break_glass_reader_refuses_another_owner() {
        let home = home();
        let credential = path(home.path());
        write_credential(&credential, VALID, 0o600);
        let uid = own_uid(home.path());
        assert_eq!(read_owned_for(&credential, uid).as_deref(), Some(VALID));
        assert_eq!(read_owned_for(&credential, uid.wrapping_add(1)), None);
    }
}

#[cfg(windows)]
#[test]
fn windows_matcher_fails_closed() {
    let home = home();
    ensure_credential(home.path()).expect("the credential is still published");
    let credential = std::fs::read_to_string(path(home.path())).expect("read credential");
    assert!(!matches(&path(home.path()), &credential));
}
