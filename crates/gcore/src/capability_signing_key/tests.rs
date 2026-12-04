use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use super::*;

const KEY_A: [u8; 32] = [0xA5; 32];
const KEY_B: [u8; 32] = *b"0123456789abcdefghijklmnopqrstuv";

fn home() -> tempfile::TempDir {
    tempfile::tempdir().expect("temporary gobby home")
}

fn key_path(home: &Path) -> std::path::PathBuf {
    home.join(CAPABILITY_SIGNING_KEY_FILENAME)
}

fn write_key(path: &Path, bytes: &[u8], mode: u32) {
    fs::write(path, bytes).expect("write key file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set key mode");
}

fn own_uid(path: &Path) -> u32 {
    fs::metadata(path).expect("stat temporary home").uid()
}

fn read_bytes(home: &Path) -> Option<[u8; 32]> {
    read_capability_signing_key(home)
        .ok()
        .map(|key| *key.as_bytes())
}

#[test]
fn the_key_path_is_the_fixed_file_name_inside_gobby_home() {
    let home = home();
    assert_eq!(
        capability_signing_key_path(home.path()),
        home.path().join("capability_signing_key"),
        "the key lives at <gobby home>/capability_signing_key"
    );
}

#[test]
fn the_refusal_reports_the_signing_key_unavailable_code() {
    assert_eq!(
        SigningKeyUnavailable::CODE,
        "signing_key_unavailable",
        "the refusal code keeps the wire spelling"
    );
    assert_eq!(
        SigningKeyUnavailable.to_string(),
        "signing_key_unavailable",
        "the refusal displays as its wire code"
    );
}

#[test]
fn an_owner_only_32_byte_key_is_read_exactly() {
    let home = home();
    write_key(&key_path(home.path()), &KEY_A, 0o600);
    assert_eq!(
        read_bytes(home.path()),
        Some(KEY_A),
        "a 0600 regular file of 32 bytes yields its bytes"
    );
}

#[test]
fn an_owner_read_only_key_is_read_exactly() {
    let home = home();
    write_key(&key_path(home.path()), &KEY_B, 0o400);
    assert_eq!(
        read_bytes(home.path()),
        Some(KEY_B),
        "a 0400 regular file of 32 bytes yields its bytes"
    );
}

#[test]
fn a_missing_key_is_refused_and_never_created() {
    let home = home();
    let path = key_path(home.path());
    let result = read_capability_signing_key(home.path());
    assert!(result.is_err(), "a missing key file is refused");
    assert!(
        fs::symlink_metadata(&path).is_err(),
        "the reader never creates the key file"
    );
}

#[test]
fn a_missing_gobby_home_is_refused() {
    let home = home();
    let absent = home.path().join("absent");
    assert!(
        read_capability_signing_key(&absent).is_err(),
        "a key under a missing gobby home is refused"
    );
}

#[test]
fn a_symlink_to_a_valid_key_is_refused() {
    let home = home();
    let target = home.path().join("real_key");
    write_key(&target, &KEY_A, 0o600);
    std::os::unix::fs::symlink(&target, key_path(home.path())).expect("symlink key");
    assert!(
        read_capability_signing_key(home.path()).is_err(),
        "the leaf is opened without following a symlink"
    );
}

#[test]
fn a_dangling_symlink_is_refused() {
    let home = home();
    std::os::unix::fs::symlink(home.path().join("nowhere"), key_path(home.path()))
        .expect("symlink key");
    assert!(
        read_capability_signing_key(home.path()).is_err(),
        "a dangling symlink at the key path is refused"
    );
}

#[test]
fn a_directory_at_the_key_path_is_refused() {
    let home = home();
    let path = key_path(home.path());
    fs::create_dir(&path).expect("directory at key path");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("set mode");
    assert!(
        read_capability_signing_key(home.path()).is_err(),
        "a directory is not a regular file"
    );
}

#[test]
fn a_fifo_at_the_key_path_is_refused_without_blocking() {
    let home = home();
    let path = key_path(home.path());
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("fifo path");
    // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
    let status = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(status, 0, "create the fifo");
    assert!(
        read_capability_signing_key(home.path()).is_err(),
        "a fifo with no writer is opened without blocking and refused"
    );
}

#[test]
fn each_group_or_other_mode_bit_is_refused() {
    for bit in [0o040, 0o020, 0o010, 0o004, 0o002, 0o001] {
        let home = home();
        let mode = 0o600 | bit;
        write_key(&key_path(home.path()), &KEY_A, mode);
        assert!(
            read_capability_signing_key(home.path()).is_err(),
            "mode {mode:o} exposes the key beyond its owner and is refused"
        );
    }
}

#[test]
fn a_key_owned_by_another_uid_is_refused() {
    let home = home();
    let path = key_path(home.path());
    write_key(&path, &KEY_A, 0o600);
    let foreign = own_uid(home.path()).wrapping_add(1);
    assert!(
        read_key_file(&path, foreign).is_err(),
        "a key whose owner is not the expected uid is refused"
    );
}

#[test]
fn a_key_owned_by_the_expected_uid_is_read_exactly() {
    let home = home();
    let path = key_path(home.path());
    write_key(&path, &KEY_B, 0o600);
    let owner = own_uid(home.path());
    assert_eq!(
        read_key_file(&path, owner).ok().map(|key| *key.as_bytes()),
        Some(KEY_B),
        "a key owned by the expected uid yields its bytes"
    );
}

#[test]
fn a_key_of_any_length_but_32_bytes_is_refused() {
    for length in [0_usize, 1, 31, 33, 64] {
        let home = home();
        write_key(&key_path(home.path()), &vec![0x5A; length], 0o600);
        assert!(
            read_capability_signing_key(home.path()).is_err(),
            "a {length}-byte key file is refused"
        );
    }
}

#[test]
fn a_rotated_key_is_read_again_on_the_next_call() {
    let home = home();
    let path = key_path(home.path());
    write_key(&path, &KEY_A, 0o600);
    assert_eq!(
        read_bytes(home.path()),
        Some(KEY_A),
        "the first key is read"
    );

    let staged = home.path().join("staged_key");
    write_key(&staged, &KEY_B, 0o600);
    fs::rename(&staged, &path).expect("rotate key");
    assert_eq!(
        read_bytes(home.path()),
        Some(KEY_B),
        "the rotated key is read, not a cached copy"
    );
}

#[test]
fn a_key_that_becomes_invalid_is_refused_on_the_next_call() {
    let home = home();
    let path = key_path(home.path());
    write_key(&path, &KEY_A, 0o600);
    assert_eq!(
        read_bytes(home.path()),
        Some(KEY_A),
        "the valid key is read"
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("widen mode");
    assert!(
        read_capability_signing_key(home.path()).is_err(),
        "a key whose mode widened after a read is refused"
    );

    fs::remove_file(&path).expect("remove key");
    assert!(
        read_capability_signing_key(home.path()).is_err(),
        "a key removed after a read is refused"
    );
}

#[test]
fn the_key_debug_form_never_shows_its_bytes() {
    let home = home();
    write_key(&key_path(home.path()), &KEY_B, 0o600);
    let key = read_capability_signing_key(home.path());
    assert_eq!(
        format!("{key:?}"),
        "Ok(CapabilitySigningKey(..))",
        "the debug form is redacted"
    );
}

fn staging_path(home: &Path) -> std::path::PathBuf {
    home.join(".capability_signing_key-staging")
}

fn ensure_bytes(home: &Path) -> Option<[u8; 32]> {
    ensure_capability_signing_key(home)
        .ok()
        .map(|key| *key.as_bytes())
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).expect("stat").mode() & 0o7777
}

// Key bytes are compared with `assert!`, so a failure never prints them.

#[test]
fn an_absent_key_is_created_owner_only_and_then_kept() {
    let home = home();
    let created = ensure_bytes(home.path());
    assert!(created.is_some(), "an absent key is created");
    assert!(
        created == read_bytes(home.path()),
        "the returned key is the one the reader accepts"
    );
    let path = key_path(home.path());
    assert_eq!(mode(&path), 0o600, "the key is owner-only");
    assert_eq!(
        fs::metadata(&path).expect("stat key").nlink(),
        1,
        "no staged link to the key is left"
    );
    let staging = staging_path(home.path());
    assert_eq!(mode(&staging), 0o700, "the staging directory is owner-only");
    assert_eq!(
        fs::read_dir(&staging).expect("staging").count(),
        0,
        "the staging directory is left empty"
    );
    assert!(
        created == ensure_bytes(home.path()),
        "a second call keeps the key"
    );

    let other = self::home();
    assert!(
        created != ensure_bytes(other.path()),
        "each home gets its own random key"
    );
}

#[test]
fn concurrent_creators_all_get_the_one_published_key() {
    let home = home();
    let start = std::sync::Barrier::new(8);
    let keys: Vec<_> = std::thread::scope(|scope| {
        let creators: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    ensure_bytes(home.path())
                })
            })
            .collect();
        creators
            .into_iter()
            .map(|creator| creator.join().expect("creator"))
            .collect()
    });
    let published = read_bytes(home.path());
    assert!(published.is_some(), "one creator publishes the key");
    assert!(
        keys.iter().all(|key| *key == published),
        "every creator returns the published key"
    );
}

#[test]
fn an_existing_key_file_is_never_replaced() {
    for (bytes, file_mode, usable) in [
        (&KEY_A[..], 0o600, true),
        (&KEY_A[..], 0o644, false),
        (&KEY_A[..31], 0o600, false),
        (&[][..], 0o600, false),
    ] {
        let home = home();
        let path = key_path(home.path());
        write_key(&path, bytes, file_mode);
        let inode = fs::metadata(&path).expect("stat key").ino();
        assert_eq!(
            ensure_bytes(home.path()).is_some(),
            usable,
            "{} bytes, mode {file_mode:o}: an unsafe or damaged key is refused",
            bytes.len()
        );
        assert_eq!(
            (fs::metadata(&path).expect("stat key").ino(), mode(&path)),
            (inode, file_mode),
            "the file is left as it was"
        );
        assert!(fs::read(&path).expect("read key") == bytes, "same bytes");
    }
}

#[test]
fn a_dangling_symlink_at_the_key_path_is_refused_and_kept() {
    let home = home();
    let target = home.path().join("nowhere");
    std::os::unix::fs::symlink(&target, key_path(home.path())).expect("symlink key");
    assert!(ensure_bytes(home.path()).is_none(), "the link is refused");
    assert!(
        fs::symlink_metadata(&target).is_err(),
        "no key is written through the link"
    );
    assert_eq!(
        fs::read_link(key_path(home.path())).expect("the link"),
        target,
        "the link is left as it was"
    );
}

#[test]
fn a_shared_staging_directory_is_refused_until_it_is_owner_only() {
    let home = home();
    let staging = staging_path(home.path());
    fs::create_dir(&staging).expect("staging");
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o750)).expect("set mode");
    assert!(ensure_bytes(home.path()).is_none(), "0750 is refused");
    assert!(
        fs::symlink_metadata(key_path(home.path())).is_err(),
        "no key is published"
    );

    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).expect("set mode");
    assert!(
        ensure_bytes(home.path()).is_some(),
        "an existing owner-only staging directory is reused"
    );
}

#[test]
fn a_symlinked_staging_directory_is_refused() {
    let home = home();
    let elsewhere = self::home();
    let staging = staging_path(home.path());
    std::os::unix::fs::symlink(elsewhere.path(), &staging).expect("symlink staging");
    assert!(ensure_bytes(home.path()).is_none(), "the link is refused");
    assert!(
        fs::symlink_metadata(key_path(home.path())).is_err(),
        "no key is published"
    );
    assert_eq!(
        fs::read_dir(elsewhere.path()).expect("elsewhere").count(),
        0,
        "nothing is staged through the link"
    );

    fs::remove_file(&staging).expect("remove the link");
    assert!(
        ensure_bytes(home.path()).is_some(),
        "the key is created once the link is gone"
    );
}

#[test]
fn a_missing_gobby_home_is_refused_and_not_created() {
    let home = home();
    let absent = home.path().join("absent");
    assert!(ensure_bytes(&absent).is_none(), "no home, no key");
    assert!(!absent.exists(), "the home is not created");
}

fn entries(directory: &Path) -> usize {
    fs::read_dir(directory).expect("list directory").count()
}

fn private_dir(path: &Path) {
    fs::create_dir(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("set mode");
}

#[test]
fn a_staging_directory_swapped_after_its_check_gets_no_key() {
    let home = home();
    let staging = staging_path(home.path());
    let moved = home.path().join("moved");
    let created = ensure_capability_signing_key_with(home.path(), || {
        fs::rename(&staging, &moved).expect("move staging");
        private_dir(&staging);
    });
    assert!(created.is_err(), "the swap is refused");
    assert!(
        fs::symlink_metadata(key_path(home.path())).is_err(),
        "no key is published"
    );
    assert_eq!(
        (entries(&staging), entries(&moved)),
        (0, 0),
        "nothing is left in either directory"
    );
}

#[test]
fn a_gobby_home_swapped_after_its_check_gets_no_key() {
    let root = home();
    let gobby_home = root.path().join("home");
    let moved = root.path().join("moved");
    private_dir(&gobby_home);
    let created = ensure_capability_signing_key_with(&gobby_home, || {
        fs::rename(&gobby_home, &moved).expect("move home");
        private_dir(&gobby_home);
        private_dir(&staging_path(&gobby_home));
    });
    assert!(created.is_err(), "the swap is refused");
    for directory in [&gobby_home, &moved] {
        assert!(
            fs::symlink_metadata(key_path(directory)).is_err(),
            "no key is published"
        );
        assert_eq!(entries(&staging_path(directory)), 0, "nothing is staged");
    }
}

#[test]
fn a_gobby_home_others_can_write_to_gets_no_key() {
    for (home_mode, usable) in [(0o770, false), (0o702, false), (0o755, true)] {
        let home = home();
        fs::set_permissions(home.path(), fs::Permissions::from_mode(home_mode)).expect("set mode");
        assert_eq!(
            ensure_bytes(home.path()).is_some(),
            usable,
            "home mode {home_mode:o}"
        );
        assert_eq!(
            entries(home.path()) != 0,
            usable,
            "home mode {home_mode:o}: a refused home is left as it was"
        );
    }
}

/// The umask is process-wide, so the case runs alone in a child of this test binary.
#[test]
fn a_restrictive_umask_leaves_no_unusable_key_or_staging_directory() {
    const CHILD: &str = "GOBBY_TEST_SIGNING_KEY_UMASK_CHILD";
    const NAME: &str = "capability_signing_key::tests::\
                        a_restrictive_umask_leaves_no_unusable_key_or_staging_directory";
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", NAME])
            .env(CHILD, "1")
            .output()
            .expect("run the child");
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "the child case passes: {stdout}"
        );
        return;
    }

    let staged = home();
    private_dir(&staging_path(staged.path()));
    // A new staging directory cannot be opened, written to or searched, in that order.
    let fresh = [0o777, 0o277, 0o177].map(|mask| (mask, home()));
    // SAFETY: `umask` cannot fail, and this process runs only this test.
    let normal = unsafe { libc::umask(0o777) };
    let created = ensure_bytes(staged.path());
    for (mask, home) in &fresh {
        // SAFETY: as above.
        unsafe { libc::umask(*mask) };
        let _ = ensure_bytes(home.path());
    }
    // SAFETY: as above.
    unsafe { libc::umask(normal) };

    assert!(created.is_some(), "the created key is readable");
    assert_eq!(mode(&key_path(staged.path())), 0o600, "the key is 0600");
    for (mask, home) in &fresh {
        assert!(
            ensure_bytes(home.path()).is_some(),
            "a home first tried under umask {mask:o} still gets its key"
        );
    }
}

/// A creator that stopped right after creating the directory under a restrictive umask.
#[test]
fn an_unusable_staging_directory_left_by_an_earlier_call_is_recovered() {
    for mode in [0o000, 0o500, 0o600] {
        let home = home();
        let staging = staging_path(home.path());
        private_dir(&staging);
        fs::set_permissions(&staging, fs::Permissions::from_mode(mode)).expect("set mode");
        let _ = ensure_bytes(home.path());
        assert!(
            ensure_bytes(home.path()).is_some(),
            "staging mode {mode:o}: the next call gets the key"
        );
    }
}

/// Whoever can write to a directory on the way to Gobby home can move the home, and the key with
/// it, out of the paths that agent sandboxes deny.
#[test]
fn a_gobby_home_under_a_parent_others_can_write_to_gets_no_key() {
    for (parent_mode, usable) in [(0o770, false), (0o702, false), (0o755, true)] {
        let root = home();
        let shared = root.path().join("shared");
        let direct = shared.join("home");
        let linked = shared.join("link");
        let target = root.path().join("target");
        private_dir(&shared);
        private_dir(&direct);
        private_dir(&target);
        std::os::unix::fs::symlink(&target, &linked).expect("link home");
        fs::set_permissions(&shared, fs::Permissions::from_mode(parent_mode)).expect("set mode");
        for gobby_home in [&direct, &linked] {
            assert_eq!(
                (ensure_bytes(gobby_home).is_some(), entries(gobby_home) != 0),
                (usable, usable),
                "parent mode {parent_mode:o}, home {gobby_home:?}: a refused home is left as it was"
            );
        }
    }
}

#[test]
fn a_gobby_home_below_the_root_owned_sticky_tmp_gets_its_key() {
    let home = tempfile::tempdir_in("/tmp").expect("home below /tmp");
    assert!(ensure_bytes(home.path()).is_some());
}

/// Every directory on this path is root's, so only the link's own owner decides.
#[test]
fn a_symlink_that_another_user_owns_in_a_sticky_directory_is_refused() {
    let place = tempfile::Builder::new()
        .make_in("/tmp", |path| std::os::unix::fs::symlink("/", path))
        .expect("link below /tmp");
    let uid = fs::symlink_metadata(place.path()).expect("stat link").uid();
    assert!(refuse_movable(place.path(), uid).is_ok(), "its own link");
    // A trailing slash makes the system look up the link's target instead of the link.
    for path in [place.path().to_path_buf(), place.path().join("")] {
        assert!(
            refuse_movable(&path, uid + 1).is_err(),
            "another user's link at {path:?}"
        );
    }
}

/// The sandbox policy removes `..` from a path before it resolves symlinks, and leaves a relative
/// path relative, so it could deny another directory than the one the key is in.
#[test]
fn a_gobby_home_path_that_the_sandbox_policy_may_read_differently_is_refused() {
    let root = home();
    let away = root.path().join("away");
    private_dir(&away);
    private_dir(&away.join("inner"));
    private_dir(&away.join("home"));
    std::os::unix::fs::symlink(away.join("inner"), root.path().join("link")).expect("link");
    let through_parent = root.path().join("link/../home");

    let here = tempfile::tempdir_in(".").expect("home in the current directory");
    let relative = std::path::PathBuf::from(here.path().file_name().expect("home name"));

    for gobby_home in [&through_parent, &relative] {
        assert_eq!(
            (ensure_bytes(gobby_home).is_some(), entries(gobby_home)),
            (false, 0),
            "{gobby_home:?}: no key is created"
        );
        write_key(&key_path(gobby_home), &KEY_A, 0o600);
        assert!(
            ensure_bytes(gobby_home).is_none(),
            "{gobby_home:?}: an existing key is refused"
        );
    }
}
