//! Archiving and restoring the files home.
#![cfg(unix)]

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

use gobby_core::{
    files_home::{CaptureStep, FilesHome, FilesHomeError},
    pid_file::{Role, claim_pid_file},
};
use gobby_maintenance::files_archive::{
    FilesArchiveError, KEY_FILE_NAMES, SpecialKind,
    bootstrap::{archived_bootstrap, require_archived_machine_id},
    maintenance_claim,
    restore::{RestoreOptions, restore_files_home},
    write::{StagedArchive, archive_files_home},
};
use serde_yaml::Mapping;
use sha2::{Digest, Sha256};
use tar::EntryType;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
/// Relative path to mode bits and, for a file, its bytes.
type Tree = BTreeMap<String, (u32, Option<Vec<u8>>)>;

/// A Gobby home and a files home beside each other, in a temporary directory.
struct Homes {
    root: tempfile::TempDir,
    gobby: PathBuf,
    files: PathBuf,
}

impl Homes {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let base = root.path().canonicalize()?;
        let (gobby, files) = (base.join("gobby-home"), base.join("files-home"));
        for home in [&gobby, &files] {
            private_dir(home)?;
        }
        fs::write(
            gobby.join("bootstrap.yaml"),
            format!(
                "datastore_mode: local\nfiles_home: {}\ndaemon_port: 60887\nbind_host: 127.0.0.1\n",
                files.display()
            ),
        )?;
        fs::set_permissions(
            gobby.join("bootstrap.yaml"),
            fs::Permissions::from_mode(0o600),
        )?;
        Ok(Self { root, gobby, files })
    }

    fn output(&self) -> TestResult<PathBuf> {
        let directory = self.root.path().canonicalize()?.join("backup");
        if !directory.exists() {
            private_dir(&directory)?;
        }
        Ok(directory.join("files_home.tar"))
    }

    fn put(&self, relative: &str, bytes: &[u8]) -> TestResult {
        let path = self.files.join(relative);
        fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        Ok(fs::write(path, bytes)?)
    }

    fn archive(&self) -> TestResult<Result<Vec<u8>, FilesArchiveError>> {
        let output = self.output()?;
        Ok(
            match archive_files_home(&self.files, &self.gobby, &output) {
                Ok(_) => Ok(fs::read(output)?),
                Err(error) => Err(error),
            },
        )
    }

    fn restore(&self, archive: impl Read + Seek) -> TestResult<Result<(), FilesArchiveError>> {
        self.restore_with(archive, RestoreOptions::default())
    }

    fn restore_with(
        &self,
        archive: impl Read + Seek,
        options: RestoreOptions<'_>,
    ) -> TestResult<Result<(), FilesArchiveError>> {
        let claim = maintenance_claim(&self.gobby)?;
        Ok(restore_files_home(archive, &self.files, options, &claim))
    }

    /// Runs Python with this Gobby home as its own.
    fn python(&self, code: &str, argument: &Path) -> TestResult {
        // uv needs the real HOME; Python gets an empty one.
        let output = Command::new("uv")
            .args(["run", "--no-sync", "--offline", "env"])
            .arg(format!("HOME={}", self.root.path().display()))
            .args(["python", "-I", "-c", code])
            .arg(argument)
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .env("GOBBY_HOME", &self.gobby)
            .env("GOBBY_TEST_PROTECT", "1")
            .env_remove("DATABASE_URL")
            .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
            .output()?;
        assert!(
            output.status.success(),
            "Python failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn mode(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

fn tree(root: &Path) -> io::Result<Tree> {
    fn walk(root: &Path, directory: &Path, found: &mut Tree) -> io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let name = path
                .strip_prefix(root)
                .map_err(io::Error::other)?
                .to_string_lossy()
                .into_owned();
            if fs::symlink_metadata(&path)?.is_dir() {
                found.insert(name, (mode(&path)?, None));
                walk(root, &path, found)?;
            } else {
                found.insert(name, (mode(&path)?, Some(fs::read(&path)?)));
            }
        }
        Ok(())
    }
    let mut found = Tree::new();
    walk(root, root, &mut found)?;
    Ok(found)
}

/// A member written as given: the tar crate itself refuses the names that these tests need.
fn member(kind: EntryType, name: &str, mode: u32, link: &str, bytes: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
    header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    let mut member = header.as_bytes().to_vec();
    member.extend_from_slice(bytes);
    member.resize(member.len().next_multiple_of(512), 0);
    member
}

fn file(name: &str, bytes: &[u8]) -> Vec<u8> {
    member(EntryType::Regular, name, 0o644, "", bytes)
}

fn archive_of(members: &[Vec<u8>]) -> Vec<u8> {
    let mut archive = members.concat();
    archive.resize(archive.len() + 1024, 0);
    archive
}

fn backup_is_empty(homes: &Homes) -> TestResult<bool> {
    let output = homes.output()?;
    Ok(fs::read_dir(output.parent().ok_or("no parent")?)?
        .next()
        .is_none())
}

const PYTHON_ARCHIVE: &str = "
import sys
from pathlib import Path
from gobby.cli.hub_backup.files_home import archive_files_home_store
archive_files_home_store(Path(sys.argv[1]))
";

const PYTHON_VERIFY_AND_RESTORE: &str = "
import sys
from pathlib import Path
from gobby.cli.hub_backup.files_home import (
    require_destination_files_home,
    restore_files_home_from_archive,
    verify_files_home_archive,
)
archive = Path(sys.argv[1])
state, _counts = verify_files_home_archive(archive)
assert state.verified
restore_files_home_from_archive(archive, require_destination_files_home())
";

#[test]
fn archives_cross_both_ways() -> TestResult {
    let source = Homes::new()?;
    source.put("USER.md", b"profile\n")?;
    source.put("_personal/notes/a b.md", "n\u{f6}te\n".as_bytes())?;
    source.put("wiki/personal/large.bin", &vec![7; 1024 * 1024 + 3])?;
    source.put(&format!("wiki/{}/deep.md", "long".repeat(40)), b"deep\n")?;
    source.put("wiki/empty.md", b"")?;
    fs::create_dir(source.files.join("wiki/no-members"))?;
    let expected: BTreeMap<_, _> = tree(&source.files)?
        .into_iter()
        .map(|(name, (_, bytes))| (name, bytes))
        .collect();

    let backup = source.root.path().canonicalize()?.join("python-backup");
    private_dir(&backup)?;
    source.python(PYTHON_ARCHIVE, &backup)?;
    let python_archive = backup.join("files/files_home.tar");
    let (by_python, by_rust) = (Homes::new()?, Homes::new()?);
    by_python.python(PYTHON_VERIFY_AND_RESTORE, &python_archive)?;
    by_rust.restore(fs::File::open(&python_archive)?)??;
    let restored = tree(&by_rust.files)?;
    assert_eq!(restored, tree(&by_python.files)?);
    let contents: BTreeMap<_, _> = restored
        .into_iter()
        .map(|(name, (_, bytes))| (name, bytes))
        .collect();
    assert_eq!(contents, expected);

    let native = source.output()?;
    let summary = archive_files_home(&source.files, &source.gobby, &native)?;
    assert_eq!(summary.members, expected.len());
    assert_eq!(summary.size_bytes, fs::metadata(&native)?.len());
    let from_native = Homes::new()?;
    from_native.python(PYTHON_VERIFY_AND_RESTORE, &native)?;
    assert_eq!(tree(&from_native.files)?, tree(&by_python.files)?);
    Ok(())
}

#[test]
fn unsafe_members_write_nothing() -> TestResult {
    let elsewhere = tempfile::NamedTempFile::new()?;
    let target = elsewhere.path().to_str().ok_or("not UTF-8")?;
    let unsafe_members = [
        member(EntryType::Symlink, "wiki/link", 0o777, target, b""),
        member(EntryType::Symlink, "wiki/link", 0o777, "../../out", b""),
        member(EntryType::Link, "wiki/hard", 0o644, "good.md", b""),
        member(EntryType::Fifo, "wiki/fifo", 0o644, "", b""),
        member(EntryType::Char, "wiki/device", 0o644, "", b""),
        file("../escaped.md", b"x"),
        file("wiki/../../escaped.md", b"x"),
        file("wiki\\..\\..\\escaped.md", b"x"),
        file("/escaped.md", b"x"),
    ];
    for (case, bad) in unsafe_members.into_iter().enumerate() {
        let homes = Homes::new()?;
        let archive = archive_of(&[file("good.md", b"good"), bad]);
        let refused = homes.restore(Cursor::new(archive))?;
        assert!(
            matches!(refused, Err(FilesArchiveError::UnsafeMember)),
            "case {case}: {refused:?}"
        );
        assert!(tree(&homes.files)?.is_empty(), "case {case}");
        assert!(!homes.root.path().join("escaped.md").exists());
    }

    let homes = Homes::new()?;
    homes.put("good.md", b"good")?;
    symlink(elsewhere.path(), homes.files.join("link"))?;
    let refused = homes.archive()?;
    assert!(
        matches!(
            refused,
            Err(FilesArchiveError::Special {
                kind: SpecialKind::Symlink,
                ..
            })
        ),
        "{:?}",
        refused.err()
    );
    assert!(backup_is_empty(&homes)?);

    let homes = Homes::new()?;
    homes.put("good.md", b"good")?;
    fs::hard_link(homes.files.join("good.md"), homes.files.join("second.md"))?;
    let refused = homes.archive()?;
    assert!(
        matches!(
            refused,
            Err(FilesArchiveError::Special {
                kind: SpecialKind::HardLink,
                ..
            })
        ),
        "{:?}",
        refused.err()
    );
    assert!(backup_is_empty(&homes)?);
    Ok(())
}

#[test]
fn a_live_daemon_refuses_the_claim() -> TestResult {
    let homes = Homes::new()?;
    let daemon = claim_pid_file(&homes.gobby.join("gobby.pid"), Role::Daemon)?;
    assert!(daemon.is_some());
    let refused = maintenance_claim(&homes.gobby).err();
    assert!(
        matches!(refused, Some(FilesArchiveError::Busy)),
        "{refused:?}"
    );
    drop(daemon);
    let claim = maintenance_claim(&homes.gobby)?;
    assert_eq!(claim.gobby_home(), homes.gobby);
    assert!(claim_pid_file(&homes.gobby.join("gobby.pid"), Role::Daemon)?.is_none());
    drop(claim);
    assert!(claim_pid_file(&homes.gobby.join("gobby.pid"), Role::Daemon)?.is_some());
    Ok(())
}

#[test]
fn the_destination_files_home_is_kept() -> TestResult {
    let destination: Mapping = serde_yaml::from_str(
        "datastore_mode: local\nfiles_home: /old\ndatabase_url: destination-dsn\n",
    )?;
    let archived = b"files_home: /archived\ndatabase_url: archived-dsn\ndaemon_port: 61000\n\
        api_key: archived-key\napi_key_id: archived-id\ncredential_rotation: archived-rotation\n";
    let text = |data: &Mapping, key: &str| data.get(key).and_then(|v| v.as_str().map(String::from));

    let merged = archived_bootstrap(&destination, archived, Path::new("/kept"), false)?;
    assert_eq!(text(&merged, "files_home").as_deref(), Some("/kept"));
    assert_eq!(
        text(&merged, "database_url").as_deref(),
        Some("destination-dsn")
    );
    assert_eq!(text(&merged, "datastore_mode").as_deref(), Some("local"));
    assert_eq!(
        merged.get("daemon_port").and_then(|v| v.as_u64()),
        Some(61000)
    );
    for dropped in ["api_key", "api_key_id", "credential_rotation"] {
        assert!(merged.get(dropped).is_none(), "{dropped}");
    }

    let merged = archived_bootstrap(&destination, archived, Path::new("/kept"), true)?;
    assert_eq!(text(&merged, "files_home").as_deref(), Some("/kept"));
    assert_eq!(text(&merged, "api_key").as_deref(), Some("archived-key"));

    let refused = archived_bootstrap(&destination, b"key: [marker", Path::new("/kept"), false);
    let Err(error @ FilesArchiveError::Bootstrap) = refused else {
        return Err(format!("unexpected {refused:?}").into());
    };
    assert!(!format!("{error} {error:?}").contains("marker"));

    require_archived_machine_id(Some(b"7d444840-9dc0-11d1-b245-5ffdce74fad2\n"))?;
    for missing in [None, Some(b"".as_slice()), Some(b"not-a-uuid".as_slice())] {
        let refused = require_archived_machine_id(missing);
        assert!(
            matches!(refused, Err(FilesArchiveError::MachineId)),
            "{refused:?}"
        );
    }
    Ok(())
}

/// Replaces `inside` with a link to `outside` while the restore reads the member behind `marker`.
struct SwappingArchive {
    archive: Cursor<Vec<u8>>,
    marker: u64,
    inside: PathBuf,
    outside: PathBuf,
    swapped: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Read for SwappingArchive {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let start = self.archive.position();
        let read = self.archive.read(buffer)?;
        let reached = start <= self.marker && self.marker < start + read as u64;
        // The check before the first write reads the archive too; the directory exists only later.
        if reached && !self.swapped.get() && self.inside.is_dir() {
            fs::rename(&self.inside, self.inside.with_extension("moved"))?;
            symlink(&self.outside, &self.inside)?;
            self.swapped.set(true);
        }
        Ok(read)
    }
}

impl Seek for SwappingArchive {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.archive.seek(position)
    }
}

#[test]
fn a_swapped_directory_is_not_followed() -> TestResult {
    let homes = Homes::new()?;
    let outside = homes.root.path().canonicalize()?.join("outside");
    private_dir(&outside)?;
    let before = [
        member(EntryType::Directory, "wiki/", 0o755, "", b""),
        file("wiki/first.md", b"first"),
    ];
    // The first data byte of the second file, behind its own header.
    let marker = before.concat().len() as u64 + 512;
    let [directory, first] = before;
    let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
    let archive = SwappingArchive {
        archive: Cursor::new(archive_of(&[
            directory,
            first,
            file("wiki/second.md", b"second"),
            file("wiki/third.md", b"third"),
        ])),
        marker,
        inside: homes.files.join("wiki"),
        outside: outside.clone(),
        swapped: swapped.clone(),
    };
    let result = homes.restore(archive)?;
    assert!(swapped.get(), "the directory was never replaced");
    assert!(result.is_err());
    assert!(tree(&outside)?.is_empty());
    Ok(())
}

#[test]
fn special_bits_and_duplicates() -> TestResult {
    let homes = Homes::new()?;
    let archive = archive_of(&[
        member(EntryType::Directory, "wiki/", 0o7777, "", b""),
        member(EntryType::Regular, "wiki/tool", 0o7777, "", b"tool"),
    ]);
    homes.restore(Cursor::new(archive))??;
    assert_eq!(mode(&homes.files.join("wiki"))?, 0o700);
    assert_eq!(mode(&homes.files.join("wiki/tool"))?, 0o600);

    for second in ["wiki/a.md", "wiki\\a.md"] {
        let homes = Homes::new()?;
        let archive = archive_of(&[file("wiki/a.md", b"one"), file(second, b"two")]);
        let refused = homes.restore(Cursor::new(archive))?;
        assert!(
            matches!(refused, Err(FilesArchiveError::Duplicate)),
            "{second}: {refused:?}"
        );
        assert!(tree(&homes.files)?.is_empty());
    }
    Ok(())
}

#[test]
fn archives_are_created_private() -> TestResult {
    let homes = Homes::new()?;
    let output = homes.output()?;
    let parent = output.parent().ok_or("no parent")?;
    let mut staged = StagedArchive::create(&output)?;
    let staging: Vec<_> = fs::read_dir(parent)?.collect::<Result<_, _>>()?;
    let [staging] = staging.as_slice() else {
        return Err("expected one staging directory".into());
    };
    assert!(staging.file_type()?.is_dir());
    assert_eq!(mode(&staging.path())?, 0o700);
    assert_eq!(
        staged.file().metadata()?.permissions().mode() & 0o7777,
        0o600
    );
    staged.file().write_all(b"archive")?;
    assert!(!output.exists());
    staged.publish()?;
    assert_eq!(mode(&output)?, 0o600);
    assert_eq!(fs::read_dir(parent)?.count(), 1);

    fs::remove_file(&output)?;
    drop(StagedArchive::create(&output)?);
    assert!(backup_is_empty(&homes)?);
    Ok(())
}

#[test]
fn an_existing_output_keeps_its_bytes() -> TestResult {
    let homes = Homes::new()?;
    homes.put("USER.md", b"profile")?;
    let output = homes.output()?;
    let refused_as_existing = |error: Option<FilesArchiveError>| {
        assert!(
            matches!(
                error,
                Some(FilesArchiveError::Io(io::ErrorKind::AlreadyExists))
            ),
            "{error:?}"
        );
    };
    // This output appears only after the first check.
    let mut staged = StagedArchive::create(&output)?;
    staged.file().write_all(b"new")?;
    fs::write(&output, b"earlier backup")?;
    refused_as_existing(staged.publish().err());
    assert_eq!(fs::read(&output)?, b"earlier backup");

    refused_as_existing(archive_files_home(&homes.files, &homes.gobby, &output).err());
    assert_eq!(fs::read(&output)?, b"earlier backup");
    let parent = output.parent().ok_or("no parent")?;
    assert_eq!(fs::read_dir(parent)?.count(), 1);
    Ok(())
}

#[test]
fn key_files_refuse_the_archive() -> TestResult {
    for name in KEY_FILE_NAMES.into_iter().chain([".Secret_KEK"]) {
        for path in [name.to_owned(), format!("wiki/deep/{name}")] {
            for directory in [false, true] {
                let homes = Homes::new()?;
                // Opening this file fails, and it sorts first: the refusal must open nothing.
                homes.put(".a-first", b"unreadable")?;
                fs::set_permissions(
                    homes.files.join(".a-first"),
                    fs::Permissions::from_mode(0o000),
                )?;
                assert!(fs::File::open(homes.files.join(".a-first")).is_err());
                if directory {
                    fs::create_dir_all(homes.files.join(&path))?;
                } else {
                    homes.put(&path, b"key-bytes")?;
                }
                let refused = homes.archive()?;
                assert!(
                    matches!(refused, Err(FilesArchiveError::KeyFile)),
                    "{path}: {:?}",
                    refused.err()
                );
                assert!(backup_is_empty(&homes)?, "{path}");
            }
        }
    }
    Ok(())
}

#[test]
fn key_files_refuse_a_restore() -> TestResult {
    // A file system that ignores case also takes the long s for `s` and the Kelvin sign for `k`.
    let spellings = [".SECRET_SALT", ".\u{17f}ecret_salt", ".secret_\u{212a}ek"];
    for name in KEY_FILE_NAMES
        .into_iter()
        .chain([".Secret_KEK"])
        .chain(spellings)
    {
        for path in [
            name.to_owned(),
            format!("wiki/deep/{name}"),
            format!("{name}/inner.md"),
        ] {
            let homes = Homes::new()?;
            let archive = archive_of(&[file("USER.md", b"profile"), file(&path, b"key-bytes")]);
            let refused = homes.restore(Cursor::new(archive))?;
            assert!(
                matches!(refused, Err(FilesArchiveError::KeyFile)),
                "{path}: {refused:?}"
            );
            assert!(tree(&homes.files)?.is_empty(), "{path}");
        }
    }
    Ok(())
}

#[test]
fn a_files_home_around_the_gobby_home_is_refused() -> TestResult {
    let homes = Homes::new()?;
    let outer = homes.root.path().canonicalize()?.join("outer");
    let inner = outer.join("deep/gobby");
    fs::create_dir_all(&inner)?;
    for directory in [&outer, &outer.join("deep"), &inner] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    // The link gives the same directory a different path text.
    let alias = homes.root.path().canonicalize()?.join("alias");
    symlink(&inner, &alias)?;
    for (files, gobby) in [(&inner, &inner), (&outer, &inner), (&inner, &alias)] {
        let claim = maintenance_claim(gobby)?;
        let refused = archive_files_home(files, gobby, &homes.output()?);
        assert!(
            matches!(refused, Err(FilesArchiveError::GobbyHomeInside)),
            "{refused:?}"
        );
        assert!(backup_is_empty(&homes)?);
        let archive = archive_of(&[file("USER.md", b"profile")]);
        let refused = restore_files_home(
            Cursor::new(archive),
            files,
            RestoreOptions::default(),
            &claim,
        );
        assert!(
            matches!(refused, Err(FilesArchiveError::GobbyHomeInside)),
            "{refused:?}"
        );
        assert!(!files.join("USER.md").exists());
    }
    Ok(())
}

/// The documented place is `files` in the Gobby home, beside the key file.
#[test]
fn the_documented_files_home_is_accepted() -> TestResult {
    let mut homes = Homes::new()?;
    fs::write(homes.gobby.join(KEY_FILE_NAMES[0]), b"fixture")?;
    homes.files = homes.gobby.join("files");
    private_dir(&homes.files)?;
    // The user's own credentials are ordinary files here.
    let names = [".env", "USER.md", "tls.key"];
    for name in names {
        homes.put(name, name.as_bytes())?;
    }
    let archive = homes.archive()??;
    for name in names {
        fs::remove_file(homes.files.join(name))?;
    }
    homes.restore(Cursor::new(archive))??;
    let expected = names.map(|name| (name.to_owned(), (0o600, Some(name.as_bytes().to_vec()))));
    assert_eq!(tree(&homes.files)?, Tree::from(expected));
    Ok(())
}

#[test]
fn the_users_own_credentials_are_archived() -> TestResult {
    let homes = Homes::new()?;
    let own = [
        "_personal/.env",
        "wiki/site.pem",
        "wiki/tls.key",
        "id_ed25519",
    ];
    for name in own {
        homes.put(name, name.as_bytes())?;
    }
    let archive = homes.archive()??;
    let restored = Homes::new()?;
    restored.restore(Cursor::new(archive))??;
    for name in own {
        assert_eq!(fs::read(restored.files.join(name))?, name.as_bytes());
    }
    Ok(())
}

#[test]
fn refusals_carry_no_path() -> TestResult {
    let homes = Homes::new()?;
    // The shared module names an entry that an interrupted removal left behind.
    let capture = homes.files.with_file_name(".files-home.gobby-capture");
    private_dir(&capture)?;
    fs::write(capture.join("marker"), b"")?;
    let parked = FilesHome::hold(&homes.files)?.parked().to_vec();
    assert_eq!(parked.len(), 1);
    let after_capture = || FilesHomeError::AfterCapture {
        step: CaptureStep::Restore,
        parked: parked.first().cloned(),
        restored: false,
    };
    for error in [
        FilesArchiveError::from(after_capture()),
        FilesArchiveError::from(FilesHomeError::StageCleanup {
            cause: Box::new(after_capture()),
            cleanup: Box::new(io::Error::other("marker").into()),
        }),
        FilesArchiveError::from(io::Error::other("marker")),
    ] {
        let mut text = format!("{error} {error:?}");
        let mut source = Error::source(&error);
        while let Some(cause) = source {
            text.push_str(&format!(" {cause} {cause:?}"));
            source = cause.source();
        }
        assert!(!text.contains("marker"), "a path is shown");
    }

    let elsewhere = tempfile::NamedTempFile::new()?;
    symlink(elsewhere.path(), homes.files.join("marker\u{1b}[2J"))?;
    let Err(error) = homes.archive()? else {
        return Err("the link was archived".into());
    };
    assert!(matches!(error, FilesArchiveError::Special { .. }));
    assert!(!format!("{error} {error:?}").contains("marker"));
    let shown = error.operator_path().ok_or("no path")?.for_terminal();
    assert!(shown.starts_with("marker"), "{shown:?}");
    assert!(!shown.chars().any(char::is_control), "{shown:?}");
    Ok(())
}

/// A member whose short header name is harmless and whose real name comes before it.
fn long_named(pax: bool, name: &str) -> Vec<u8> {
    let extension = if pax {
        let rest = format!(" path={name}\n");
        // The record length counts its own digits.
        let length = (1..=4)
            .map(|digits| rest.len() + digits)
            .find(|length| length.to_string().len() + rest.len() == *length)
            .unwrap_or_default();
        let record = format!("{length}{rest}");
        member(EntryType::XHeader, "pax", 0o644, "", record.as_bytes())
    } else {
        let bytes = [name.as_bytes(), b"\0"].concat();
        member(EntryType::GNULongName, "././@LongLink", 0o644, "", &bytes)
    };
    [extension, file("harmless.md", b"x")].concat()
}

#[test]
fn long_member_names_are_checked() -> TestResult {
    let long = "long".repeat(40);
    for pax in [true, false] {
        // Control: the long name is the one that counts.
        let homes = Homes::new()?;
        let name = format!("wiki/{long}.md");
        homes.restore(Cursor::new(archive_of(&[long_named(pax, &name)])))??;
        assert!(homes.files.join(&name).is_file());
        assert!(!homes.files.join("harmless.md").exists());

        for name in [
            format!("wiki/{long}/../../../escaped.md"),
            format!("wiki/{long}/.secret_kek"),
            format!("wiki/{long}/.Secret_Salt/inner.md"),
        ] {
            let homes = Homes::new()?;
            let archive = archive_of(&[file("good.md", b"good"), long_named(pax, &name)]);
            let refused = homes.restore(Cursor::new(archive))?;
            let expected = if name.contains("..") {
                matches!(refused, Err(FilesArchiveError::UnsafeMember))
            } else {
                matches!(refused, Err(FilesArchiveError::KeyFile))
            };
            assert!(expected, "pax {pax}: {refused:?}");
            assert!(tree(&homes.files)?.is_empty());
            assert!(!homes.files.with_file_name("escaped.md").exists());
        }
    }
    Ok(())
}

#[test]
fn links_in_the_destination_are_not_followed() -> TestResult {
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("a.md"), b"outside")?;
    let before = tree(outside.path())?;
    for (link, target) in [
        ("wiki", outside.path().to_owned()),
        ("wiki/a.md", outside.path().join("a.md")),
        ("wiki/a.md", outside.path().join("missing.md")),
    ] {
        let homes = Homes::new()?;
        if link != "wiki" {
            private_dir(&homes.files.join("wiki"))?;
        }
        symlink(target, homes.files.join(link))?;
        let refused = homes.restore(Cursor::new(archive_of(&[file("wiki/a.md", b"new")])))?;
        assert!(
            matches!(refused, Err(FilesArchiveError::FilesHome(_))),
            "{link}: {refused:?}"
        );
        assert_eq!(tree(outside.path())?, before);
        assert!(fs::symlink_metadata(homes.files.join(link))?.is_symlink());
    }
    Ok(())
}

#[test]
fn the_recorded_hash_must_match() -> TestResult {
    let homes = Homes::new()?;
    let wrong = "0".repeat(64);
    let options = RestoreOptions {
        expected_sha256: Some(&wrong),
        ..RestoreOptions::default()
    };
    let archive = archive_of(&[file("USER.md", b"profile")]);
    let refused = homes.restore_with(Cursor::new(archive), options)?;
    assert!(
        matches!(refused, Err(FilesArchiveError::Hash)),
        "{refused:?}"
    );
    assert!(tree(&homes.files)?.is_empty());

    let source = Homes::new()?;
    source.put("USER.md", b"profile")?;
    let output = source.output()?;
    let summary = archive_files_home(&source.files, &source.gobby, &output)?;
    let options = RestoreOptions {
        expected_sha256: Some(&summary.sha256),
        ..RestoreOptions::default()
    };
    homes.restore_with(fs::File::open(output)?, options)??;
    assert_eq!(fs::read(homes.files.join("USER.md"))?, b"profile");
    Ok(())
}

/// Gives other bytes once it was read to its end.
struct ChangingArchive {
    archive: Cursor<Vec<u8>>,
    later: Option<Vec<u8>>,
}

impl Read for ChangingArchive {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.archive.read(buffer)?;
        if read == 0
            && let Some(later) = self.later.take()
        {
            *self.archive.get_mut() = later;
        }
        Ok(read)
    }
}

impl Seek for ChangingArchive {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.archive.seek(position)
    }
}

#[test]
fn only_the_checked_bytes_are_published() -> TestResult {
    let homes = Homes::new()?;
    let checked = archive_of(&[file("USER.md", b"checked")]);
    let sha256: String = Sha256::digest(&checked)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let options = RestoreOptions {
        expected_sha256: Some(&sha256),
        ..RestoreOptions::default()
    };
    // Control: the hash is the right one.
    homes.restore_with(Cursor::new(checked.clone()), options)??;
    fs::remove_file(homes.files.join("USER.md"))?;

    let archive = ChangingArchive {
        archive: Cursor::new(checked),
        later: Some(archive_of(&[file("USER.md", b"altered")])),
    };
    let refused = homes.restore_with(archive, options)?;
    assert!(
        matches!(refused, Err(FilesArchiveError::Hash)),
        "{refused:?}"
    );
    assert!(tree(&homes.files)?.is_empty());
    Ok(())
}

/// Names that differ only in letter case are one entry on some file systems and two on others.
#[test]
fn an_alias_does_not_replace_an_earlier_member() -> TestResult {
    let homes = Homes::new()?;
    fs::write(homes.root.path().join("probe"), b"")?;
    let ignores_case = homes.root.path().join("PROBE").exists();
    for (first, second) in [
        ("wiki/a.md", "wiki/A.md"),
        ("wiki/a.md", "WIKI/a.md"),
        ("wiki/a.md", "WIKI/b.md"),
    ] {
        let homes = Homes::new()?;
        let archive = archive_of(&[file(first, b"first"), file(second, b"second")]);
        let result = homes.restore(Cursor::new(archive))?;
        if ignores_case {
            assert!(
                matches!(result, Err(FilesArchiveError::Duplicate)),
                "{second}: {result:?}"
            );
        } else {
            result?;
            assert_eq!(fs::read(homes.files.join(second))?, b"second");
        }
        assert_eq!(fs::read(homes.files.join(first))?, b"first");
    }

    // The names differ in a directory above the parent, with and without directory members.
    let folder = |name| member(EntryType::Directory, name, 0o755, "", b"");
    for members in [
        vec![file("Wiki/x/a.md", b"a"), file("wiki/y/b.md", b"b")],
        vec![folder("Wiki/x/"), folder("wiki/y/")],
    ] {
        let homes = Homes::new()?;
        let result = homes.restore(Cursor::new(archive_of(&members)))?;
        assert!(homes.files.join("Wiki/x").is_dir());
        if ignores_case {
            assert!(
                matches!(result, Err(FilesArchiveError::Duplicate)),
                "{result:?}"
            );
            assert!(!homes.files.join("Wiki/y").exists());
        } else {
            result?;
            assert!(homes.files.join("wiki/y").is_dir());
        }
    }

    // One name is a file and the other a directory.
    let directory = || member(EntryType::Directory, "WIKI/", 0o755, "", b"");
    for (members, first) in [
        ([file("wiki", b"first"), file("WIKI/a.md", b"a")], "wiki"),
        ([file("wiki", b"first"), directory()], "wiki"),
        ([directory(), file("wiki", b"second")], "WIKI"),
    ] {
        let homes = Homes::new()?;
        let result = homes.restore(Cursor::new(archive_of(&members)))?;
        assert_eq!(result.is_err(), ignores_case, "{first}: {result:?}");
        if first == "wiki" {
            assert_eq!(fs::read(homes.files.join(first))?, b"first");
        } else {
            assert!(homes.files.join(first).is_dir());
        }
    }
    Ok(())
}

/// The limits are Python's: 100,000 members and 100 GiB of file bytes.
#[test]
fn the_limits_refuse_before_the_first_write() -> TestResult {
    let homes = Homes::new()?;
    let members: Vec<_> = (0..=100_000)
        .map(|number| member(EntryType::Directory, &format!("d{number}/"), 0o755, "", b""))
        .collect();
    let refused = homes.restore(Cursor::new(archive_of(&members)))?;
    assert!(
        matches!(refused, Err(FilesArchiveError::Limit)),
        "{refused:?}"
    );
    assert!(tree(&homes.files)?.is_empty());

    // The header alone claims the size; its bytes never come.
    let mut header = tar::Header::new_gnu();
    header.set_path("large.bin")?;
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    header.set_size(100 * 1024 * 1024 * 1024 + 1);
    header.set_cksum();
    let archive = archive_of(&[file("good.md", b"good"), header.as_bytes().to_vec()]);
    let refused = homes.restore(Cursor::new(archive))?;
    assert!(
        matches!(refused, Err(FilesArchiveError::Limit)),
        "{refused:?}"
    );
    assert!(tree(&homes.files)?.is_empty());
    Ok(())
}

#[test]
fn an_output_inside_the_files_home_is_refused() -> TestResult {
    let homes = Homes::new()?;
    homes.put("wiki/a.md", b"a")?;
    let before = tree(&homes.files)?;
    let alias = homes.files.with_file_name("alias");
    symlink(&homes.files, &alias)?;
    for output in [
        homes.files.join("files_home.tar"),
        homes.files.join("wiki/files_home.tar"),
        alias.join("wiki/files_home.tar"),
    ] {
        let refused = archive_files_home(&homes.files, &homes.gobby, &output);
        assert!(
            matches!(refused, Err(FilesArchiveError::OutputInsideSource)),
            "{refused:?}"
        );
        assert_eq!(tree(&homes.files)?, before);
    }
    Ok(())
}

/// The same names stay protected from commands that agents run.
#[test]
fn the_key_names_match_the_protected_list() {
    let protected = include_str!("../../gworkflows/src/condition/helpers/credential_file.rs");
    let names = KEY_FILE_NAMES.map(|name| format!("{name:?}")).join(", ");
    assert!(protected.contains(&format!("const ANY_DEPTH: [&str; 2] = [{names}];")));
}
