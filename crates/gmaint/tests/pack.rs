//! Packing and unpacking an installation.

#![cfg(any(target_os = "linux", target_vendor = "apple"))]

use std::error::Error;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use flate2::{Compression, write::GzEncoder};
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::durable_file::try_exclusive_file_lock;
use gobby_core::files_home::FilesHomeError;
use gobby_core::pid_file::{Role, claim_pid_file};
use gobby_maintenance::files_archive::{FilesArchiveError, maintenance_claim};
use gobby_maintenance::hub_backup::integrity::file_digest;
use gobby_maintenance::pack::{ArchiveError, Locations, PackArchive, PackBootstrap, UnpackPlan};
use gobby_maintenance::postgres_backup::{
    DUMP_NAME, Database, Inspection, METADATA_NAME, PostgresBackup, RestoreOptions, SUMS_NAME,
};
use serde_json::json;
use tar::{Builder, EntryType, Header};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[test]
fn pack_uses_one_bootstrap_after_replacement() -> TestResult {
    let source = Installation::new()?;
    let selected = source.root.path().join("selected.yaml");
    let database_url = "postgresql://gobby_test@127.0.0.1:60892/original";
    let original = format!(
        "files_home: {}\ndatabase_url: {database_url}\n",
        source.files.display()
    );
    fs::write(&selected, &original)?;
    let claim = maintenance_claim(&source.home)?;
    let bootstrap = PackBootstrap::capture(claim.gobby_home(), Some(&selected))?;

    let replacement = source.root.path().join("replacement.yaml");
    fs::write(
        &replacement,
        "files_home: /different-files\ndatabase_url: postgresql://gobby_test@127.0.0.1:60892/replacement\n",
    )?;
    fs::rename(replacement, selected)?;

    assert_eq!(bootstrap.files_home(), Some(source.files.as_path()));
    assert_eq!(bootstrap.database_url(), Some(database_url));
    let output = source.output();
    let locations = source.locations();
    let mut writer = PackArchive::create(&locations, &output, &claim)?;
    assert!(writer.append_bootstrap(&bootstrap)?);
    writer.publish()?;

    let decoder = flate2::read::GzDecoder::new(File::open(output)?);
    let mut archive = tar::Archive::new(decoder);
    let mut entries = archive.entries()?;
    let mut entry = entries.next().expect("captured bootstrap is present")?;
    assert_eq!(entry.path()?.as_ref(), Path::new("gobby/bootstrap.yaml"));
    assert_eq!(entry.header().mode()?, 0o600);
    let mut archived = String::new();
    entry.read_to_string(&mut archived)?;
    assert_eq!(archived, original);
    assert!(entries.next().is_none());
    Ok(())
}

#[test]
fn pack_enforces_the_bootstrap_filename_mode_before_using_its_settings() -> TestResult {
    let source = Installation::new()?;
    let canonical = source.home.join("bootstrap.yaml");
    let alternate = source.home.join("alternate.yaml");
    let files = format!("files_home: {}\n", source.files.display());
    fs::write(&canonical, &files)?;
    fs::set_permissions(&canonical, Permissions::from_mode(0o644))?;
    let omitted = PackBootstrap::capture(&source.home, None)?;
    assert_eq!(omitted.files_home(), None);
    assert_eq!(omitted.archived_size(), None);

    let with_database = format!("{files}database_url: postgresql://localhost/gobby\n");
    fs::write(&canonical, &with_database)?;
    let refusal = PackBootstrap::capture(&source.home, None)
        .err()
        .expect("insecure dump config must be refused");
    assert!(refusal.to_string().contains("permissions must be 0600"));

    fs::write(&alternate, &with_database)?;
    fs::set_permissions(&alternate, Permissions::from_mode(0o644))?;
    let admitted = PackBootstrap::capture(&source.home, Some(&alternate))?;
    assert_eq!(admitted.files_home(), Some(source.files.as_path()));
    assert_eq!(
        admitted.database_url(),
        Some("postgresql://localhost/gobby")
    );
    Ok(())
}

struct Installation {
    root: tempfile::TempDir,
    home: PathBuf,
    files: PathBuf,
    project: PathBuf,
    project_gobby: PathBuf,
}

impl Installation {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let files = root.path().join("files");
        let project = root.path().join("project");
        let project_gobby = project.join(".gobby");
        for path in [&home, &files] {
            fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        for path in [&project, &project_gobby] {
            fs::create_dir(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(Self {
            root,
            home,
            files,
            project,
            project_gobby,
        })
    }

    fn locations(&self) -> Locations<'_> {
        Locations {
            home: &self.home,
            files_home: &self.files,
            project_gobby: &self.project_gobby,
        }
    }

    fn output(&self) -> PathBuf {
        self.root.path().join("pack.tar.gz")
    }

    fn configure_files_home(&self) -> TestResult {
        let bootstrap = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.home.join("bootstrap.yaml"))?;
        serde_json::to_writer(bootstrap, &json!({"files_home": self.files}))?;
        Ok(())
    }

    fn python(&self, code: &str, archive: &Path, extra: &[&str]) -> TestResult {
        let output = Command::new("uv")
            .args(["run", "--no-sync", "--offline", "env"])
            .arg(format!("HOME={}", self.root.path().display()))
            .args(["python", "-I", "-c", code])
            .arg(archive)
            .args(extra)
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .env("GOBBY_HOME", &self.home)
            .env("GOBBY_TEST_PACK_FILES", &self.files)
            .env("GOBBY_TEST_PACK_PROJECT", &self.project)
            .env("GOBBY_TEST_PROTECT", "1")
            .env_remove("DATABASE_URL")
            .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
            .env_remove("VIRTUAL_ENV")
            .output()?;
        assert!(
            output.status.success(),
            "isolated Python archive operation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}

const PYTHON_PACK: &str = r#"
from os import environ
from pathlib import Path
from sys import argv
from gobby.cli.hub_backup.files_home import write_restricted_archive
from gobby.cli.utils import get_gobby_home

home = get_gobby_home()
files = Path(environ["GOBBY_TEST_PACK_FILES"])
write_restricted_archive(
    Path(argv[1]),
    [
        ("gobby/config", home / "config"),
        ("gobby/machine_id", home / "machine_id"),
        ("gobby/.secret_kek", home / ".secret_kek"),
        ("gobby/files", files),
    ],
    files_home=files,
    source_roots=(home,),
)
"#;

const PYTHON_UNPACK: &str = r#"
from importlib import import_module
from os import chdir, environ
from pathlib import Path
from sys import argv
from unittest.mock import patch
from click.testing import CliRunner

pack = import_module("gobby.cli.pack")
chdir(environ["GOBBY_TEST_PACK_PROJECT"])
with (
    patch.object(pack, "_daemon_is_running", return_value=False),
    patch.object(pack, "_stop_docker_services", return_value=False),
    patch.object(pack, "require_destination_files_home",
                 return_value=Path(environ["GOBBY_TEST_PACK_FILES"])),
):
    result = CliRunner().invoke(pack.unpack, [argv[1], "--no-docker", "--no-postgres", "--force"])
if len(argv) > 2:
    assert result.exit_code == 1, result.output
    assert result.output == f"Error: {argv[2]}\n", result.output
else:
    assert result.exit_code == 0, (result.output, result.exception)
"#;

const PYTHON_MERGE_BOOTSTRAP: &str = r#"
import os
import sys
import tarfile
from pathlib import Path
from gobby.cli.hub_backup.files_home import merge_bootstrap_preserving_files_home

with tarfile.open(sys.argv[1], "r:gz") as archive:
    archived = archive.extractfile("gobby/bootstrap.yaml").read()
merge_bootstrap_preserving_files_home(
    Path(os.environ["GOBBY_HOME"]) / "expected-bootstrap.yaml",
    archived,
    Path(os.environ["GOBBY_TEST_PACK_FILES"]),
    restore_identity=sys.argv[2] == "1",
)
"#;

const DESTINATION_BOOTSTRAP: &[u8] = b"database_url: postgresql://gobby_test:fixture@127.0.0.1:60892/gobby_test\n\
    credential_rotation: {role: gobby_test, pending_password: pending-fixture, previous_password: previous-fixture}\n\
    files_home: /fixture/destination\napi_key: destination-fixture-key\n";
const ARCHIVED_BOOTSTRAP: &[u8] = b"database_url: archive-fixture\n\
    credential_rotation: {state: archive}\nfiles_home: /fixture/archive\n\
    api_key: archive-fixture-key\napi_key_id: archive-fixture-id\nhttp_port: 12345\n";
const ARCHIVED_MACHINE_ID: &[u8] = b"00000000-0000-4000-8000-000000000001\n";
const REMOTE_BOOTSTRAP: &[u8] = b"datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:60891\n";

fn append(
    tar: &mut Builder<GzEncoder<File>>,
    kind: EntryType,
    name: &str,
    mode: u32,
    contents: &[u8],
) -> TestResult {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(contents.len().try_into()?);
    let raw = header.as_gnu_mut().ok_or("expected GNU tar header")?;
    raw.name[..name.len()].copy_from_slice(name.as_bytes());
    header.set_cksum();
    tar.append(&header, contents)?;
    Ok(())
}

fn archive(path: &Path, members: &[(EntryType, &str, u32, &[u8])]) -> TestResult {
    let mut tar = Builder::new(GzEncoder::new(File::create(path)?, Compression::fast()));
    for &(kind, name, mode, contents) in members {
        append(&mut tar, kind, name, mode, contents)?;
    }
    tar.into_inner()?.finish()?;
    Ok(())
}

fn mode(path: &Path) -> TestResult<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
}

#[test]
fn unsafe_members_match_python() -> TestResult {
    let host = Installation::new()?;
    let output = host.output();
    fs::write(host.home.join("good"), b"original")?;
    let cases = [
        (
            EntryType::Symlink,
            "gobby/link",
            "only regular files and directories are supported",
        ),
        (
            EntryType::new(b'1'),
            "gobby/hard",
            "only regular files and directories are supported",
        ),
        (
            EntryType::Fifo,
            "gobby/fifo",
            "only regular files and directories are supported",
        ),
        (
            EntryType::Regular,
            "gobby//absolute",
            "absolute paths are not allowed",
        ),
        (
            EntryType::Regular,
            "gobby/C:/absolute",
            "absolute paths are not allowed",
        ),
        (
            EntryType::Regular,
            "gobby/../escape",
            "parent-directory traversal is not allowed",
        ),
    ];
    for (kind, name, reason) in cases {
        let message = format!("Unsafe archive member '{name}': {reason}");
        archive(
            &output,
            &[
                (EntryType::Regular, "gobby/good", 0o600, b"replacement"),
                (kind, name, 0o600, b""),
            ],
        )?;
        host.python(PYTHON_UNPACK, &output, &[&message])?;
        assert_eq!(
            UnpackPlan::prepare(&host.locations(), &output, false)
                .expect_err("unsafe member must be refused during preparation")
                .to_string(),
            message
        );
        assert_eq!(fs::read(host.home.join("good"))?, b"original");
        assert!(!host.root.path().join("escape").exists());
        assert_eq!(fs::read_dir(&host.home)?.count(), 1);
    }
    Ok(())
}

#[test]
fn archives_cross_both_ways() -> TestResult {
    let source = Installation::new()?;
    source.configure_files_home()?;
    fs::create_dir(source.home.join("config"))?;
    fs::write(source.home.join("config/nested"), b"fixture data")?;
    fs::write(source.home.join("machine_id"), b"fixture machine")?;
    fs::write(source.home.join(".secret_kek"), b"synthetic key fixture")?;
    fs::write(source.files.join("asset"), b"files home fixture")?;
    let output = source.output();
    source.python(PYTHON_PACK, &output, &[])?;

    let target = Installation::new()?;
    let claim = maintenance_claim(&target.home)?;
    let locations = target.locations();
    let plan = UnpackPlan::prepare(&locations, &output, false)?;
    let replacement = source.root.path().join("replacement");
    archive(
        &replacement,
        &[(
            EntryType::Regular,
            "gobby/config/nested",
            0o600,
            b"unvalidated data",
        )],
    )?;
    fs::rename(replacement, &output)?;
    plan.apply(&claim)?;
    assert_eq!(
        fs::read(target.home.join("config/nested"))?,
        b"fixture data"
    );
    assert!(!target.home.join("machine_id").exists());
    assert_eq!(
        fs::read(target.home.join(".secret_kek"))?,
        b"synthetic key fixture"
    );
    assert_eq!(fs::read(target.files.join("asset"))?, b"files home fixture");

    fs::hard_link(
        target.home.join("config/nested"),
        target.home.join("config/second"),
    )?;
    let mut writer = PackArchive::create(&locations, &output, &claim)?;
    writer.append_home(Path::new("config"))?;
    writer.append_files_home()?;
    writer.publish()?;

    let restored = Installation::new()?;
    restored.configure_files_home()?;
    restored.python(PYTHON_UNPACK, &output, &[])?;
    for name in ["nested", "second"] {
        assert_eq!(
            fs::read(restored.home.join("config").join(name))?,
            b"fixture data"
        );
    }
    assert_eq!(
        fs::read(restored.files.join("asset"))?,
        b"files home fixture"
    );
    Ok(())
}

#[test]
fn unpack_writes_through_held_directories() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let locations = target.locations();
    let claim = maintenance_claim(&target.home)?;
    let current = target.home.join("current");
    fs::write(&current, b"untouched")?;
    fs::set_permissions(&current, Permissions::from_mode(0o6750))?;
    let good = (
        EntryType::Regular,
        "gobby/current",
        0o7777,
        b"replacement".as_slice(),
    );
    archive(&output, &[good, good])?;
    assert!(UnpackPlan::prepare(&locations, &output, false).is_err());
    assert_eq!(fs::read(&current)?, b"untouched");

    let chosen = target.home.join("chosen");
    fs::create_dir(&chosen)?;
    let child = (
        EntryType::Regular,
        "gobby/chosen/new",
        0o7777,
        b"new".as_slice(),
    );
    let outside = target.root.path().join("outside");
    fs::create_dir(&outside)?;
    archive(&output, &[child])?;
    let plan = UnpackPlan::prepare(&locations, &output, false)?;
    fs::rename(&chosen, target.home.join("moved"))?;
    symlink(&outside, &chosen)?;
    assert!(plan.apply(&claim).is_err());
    assert_eq!(fs::read_dir(&outside)?.count(), 0);

    archive(
        &output,
        &[
            good,
            (EntryType::Directory, "gobby/newdir", 0o4555, b""),
            (EntryType::Regular, "gobby/newdir/newfile", 0o6777, b"new"),
            (EntryType::Directory, "gobby/files/assets", 0o755, b""),
            (
                EntryType::Regular,
                "gobby/files/assets/new",
                0o644,
                b"asset",
            ),
        ],
    )?;
    UnpackPlan::prepare(&locations, &output, false)?.apply(&claim)?;
    assert_eq!(fs::read(&current)?, b"replacement");
    assert_eq!(mode(&current)?, 0o750);
    assert_eq!(fs::read(target.home.join("newdir/newfile"))?, b"new");
    assert_eq!(mode(&target.home.join("newdir/newfile"))?, 0o755);
    assert_eq!(mode(&target.home.join("newdir"))?, 0o555);
    assert_eq!(mode(&target.files.join("assets"))?, 0o700);
    assert_eq!(mode(&target.files.join("assets/new"))?, 0o600);
    assert_eq!(fs::read(target.files.join("assets/new"))?, b"asset");
    fs::set_permissions(target.home.join("newdir"), Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn unpack_preserves_project_paths_and_checks_the_prepared_identity() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let locations = target.locations();
    let claim = maintenance_claim(&target.home)?;
    archive(
        &output,
        &[(
            EntryType::Regular,
            "project-gobby/report",
            0o644,
            b"project",
        )],
    )?;

    for permissions in [0o755, 0o775] {
        for folder in [&target.project, &target.project_gobby] {
            fs::set_permissions(folder, Permissions::from_mode(permissions))?;
        }
        UnpackPlan::prepare(&locations, &output, false)?.apply(&claim)?;
        assert_eq!(fs::read(target.project_gobby.join("report"))?, b"project");
        fs::remove_file(target.project_gobby.join("report"))?;
    }

    let linked_folder = target.project.join("settings");
    fs::rename(&target.project_gobby, &linked_folder)?;
    symlink(&linked_folder, &target.project_gobby)?;
    UnpackPlan::prepare(&locations, &output, false)?.apply(&claim)?;
    assert_eq!(fs::read(linked_folder.join("report"))?, b"project");

    let plan = UnpackPlan::prepare(&locations, &output, false)?;
    fs::remove_file(&target.project_gobby)?;
    fs::create_dir(&target.project_gobby)?;
    let error = plan
        .apply(&claim)
        .expect_err("the prepared project changed");
    assert!(matches!(
        error,
        ArchiveError::FilesHome(FilesHomeError::IdentityChanged)
    ));
    assert!(!target.project_gobby.join("report").exists());
    Ok(())
}

struct DatabaseProbe<'a> {
    pid: &'a Path,
    last_file: &'a Path,
    reset_called: AtomicBool,
}

impl Database for DatabaseProbe<'_> {
    async fn inspect(&self, _: &str) -> Result<Inspection, String> {
        Ok(Inspection {
            server_version: "18.1".into(),
            pg_search: true,
            pgaudit: true,
            pgcrypto: true,
        })
    }

    async fn reset(&self, _: &str) -> Result<(), String> {
        assert!(!self.last_file.exists());
        assert!(
            claim_pid_file(self.pid, Role::Daemon)
                .map_err(|error| error.to_string())?
                .is_none()
        );
        self.reset_called.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn release_restored_epoch(&self, _: &str) -> Result<Option<Uuid>, String> {
        assert!(
            claim_pid_file(self.pid, Role::Daemon)
                .map_err(|error| error.to_string())?
                .is_none()
        );
        Ok(None)
    }
}

#[tokio::test]
async fn no_daemon_starts_during_an_unpack() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let dump = b"synthetic postgres fixture";
    let dump_path = target.root.path().join(DUMP_NAME);
    fs::write(&dump_path, dump)?;
    let (digest, _) = file_digest(&dump_path)?;
    let metadata = json!({"dump_sha256": digest}).to_string();
    let checksums = format!("{digest}  {DUMP_NAME}\n");
    let dump_member = format!("gobby/postgres/{DUMP_NAME}");
    let metadata_member = format!("gobby/postgres/{METADATA_NAME}");
    let sums_member = format!("gobby/postgres/{SUMS_NAME}");
    archive(
        &output,
        &[
            (EntryType::Regular, &dump_member, 0o600, dump),
            (
                EntryType::Regular,
                &metadata_member,
                0o600,
                metadata.as_bytes(),
            ),
            (
                EntryType::Regular,
                &sums_member,
                0o600,
                checksums.as_bytes(),
            ),
            (EntryType::Regular, "gobby/last", 0o600, b"last write"),
        ],
    )?;
    let bootstrap = target.home.join("bootstrap.yaml");
    fs::write(
        &bootstrap,
        "database_url: postgresql://gobby_test:fixture@127.0.0.1:60892/gobby_test\n",
    )?;
    fs::set_permissions(&bootstrap, Permissions::from_mode(0o600))?;
    let docker = target.root.path().join("docker");
    fs::write(
        &docker,
        "#!/bin/sh\ncase \"$*\" in *--list*) exit 0 ;; esac\n/bin/cat > received\n",
    )?;
    fs::set_permissions(&docker, Permissions::from_mode(0o700))?;
    let postgres = PostgresBackup::new(
        target.home.clone(),
        ProviderEnvironment::from([
            ("PATH".into(), target.root.path().as_os_str().to_owned()),
            ("GOBBY_TEST_PROTECT".into(), "1".into()),
            ("GOBBY_TEST_ALLOW_DOCKER".into(), "1".into()),
        ]),
    );
    let plan = UnpackPlan::prepare(&target.locations(), &output, false)?;
    let claim = maintenance_claim(&target.home)?;
    let pid = target.home.join("gobby.pid");
    let last_file = target.home.join("last");
    let database = DatabaseProbe {
        pid: &pid,
        last_file: &last_file,
        reset_called: AtomicBool::new(false),
    };
    assert!(!last_file.exists());
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
    plan.restore_postgres(
        &claim,
        &postgres,
        &database,
        RestoreOptions {
            clean: true,
            ..RestoreOptions::default()
        },
        &CancelSignal::new(),
    )
    .await?;
    assert!(database.reset_called.load(Ordering::Relaxed));
    assert_eq!(fs::read(target.home.join("received"))?, dump);
    assert!(!last_file.exists());
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
    plan.apply(&claim)?;
    assert_eq!(fs::read(last_file)?, b"last write");
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
    drop(claim);
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
    Ok(())
}

#[test]
fn unpack_refuses_maintenance_control_members_during_preparation() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let claim = maintenance_claim(&target.home)?;
    let pid = target.home.join("gobby.pid");
    let ordinary = target.home.join("ordinary");
    fs::write(&ordinary, b"original")?;

    for name in [
        "gobby/gobby.pid",
        "gobby/gobby.pid.lock",
        "gobby/managed-services.lock",
        "gobby/GOBBY.PID",
        "gobby/./gobby.pid",
        "gobby/gobby.pid/x",
    ] {
        archive(
            &output,
            &[
                (EntryType::Regular, "gobby/ordinary", 0o600, b"replacement"),
                (EntryType::Regular, name, 0o600, b""),
            ],
        )?;
        let error = UnpackPlan::prepare(&target.locations(), &output, false)
            .expect_err("maintenance control members must be refused during preparation");
        assert!(
            error.to_string().contains("maintenance control path"),
            "unexpected rejection for {name}: {error}"
        );
        assert_eq!(fs::read(&ordinary)?, b"original");
        assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
    }

    drop(claim);
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
    Ok(())
}

#[test]
fn unpack_refuses_control_members_mapped_into_the_gobby_home() -> TestResult {
    let target = Installation::new()?;
    fs::set_permissions(target.root.path(), fs::Permissions::from_mode(0o755))?;
    let output = target.output();
    let _claim = maintenance_claim(&target.home)?;
    let pid = target.home.join("gobby.pid");
    let ordinary = target.home.join("ordinary");
    fs::write(&ordinary, b"original")?;
    let same_directory = target.home.join(".");
    let cases = [
        (
            Locations {
                files_home: &same_directory,
                ..target.locations()
            },
            "gobby/files/gobby.pid",
        ),
        (
            Locations {
                project_gobby: &same_directory,
                ..target.locations()
            },
            "project-gobby/bootstrap.yaml",
        ),
        (
            Locations {
                project_gobby: target.root.path(),
                ..target.locations()
            },
            "project-gobby/home/machine_id",
        ),
    ];

    for (locations, name) in cases {
        archive(
            &output,
            &[
                (EntryType::Regular, "gobby/ordinary", 0o600, b"replacement"),
                (EntryType::Regular, name, 0o600, b""),
            ],
        )?;
        let error = UnpackPlan::prepare(&locations, &output, false)
            .expect_err("a member targeting the Gobby home control namespace must be refused");
        assert!(
            error.to_string().contains("maintenance control path"),
            "unexpected member rejection: {error}"
        );
        assert_eq!(fs::read(&ordinary)?, b"original");
        assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
    }
    let harmless = Locations {
        project_gobby: &same_directory,
        ..target.locations()
    };
    archive(
        &output,
        &[(EntryType::Regular, "project-gobby/report", 0o600, b"")],
    )?;
    UnpackPlan::prepare(&harmless, &output, false)?;
    Ok(())
}

#[tokio::test]
async fn the_bootstrap_is_published_atomically() -> TestResult {
    for restore_identity in [false, true] {
        let target = Installation::new()?;
        let output = target.output();
        let path = target.home.join("bootstrap.yaml");
        let expected = target.home.join("expected-bootstrap.yaml");
        let mut original = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        fs::write(&path, DESTINATION_BOOTSTRAP)?;
        fs::copy(&path, &expected)?;
        archive(
            &output,
            &[
                (
                    EntryType::Regular,
                    "gobby/bootstrap.yaml",
                    0o644,
                    ARCHIVED_BOOTSTRAP,
                ),
                (
                    EntryType::Regular,
                    "gobby/machine_id",
                    0o600,
                    ARCHIVED_MACHINE_ID,
                ),
            ],
        )?;
        target.python(
            PYTHON_MERGE_BOOTSTRAP,
            &output,
            &[if restore_identity { "1" } else { "0" }],
        )?;
        let plan = UnpackPlan::prepare(&target.locations(), &output, restore_identity)?;
        let claim = maintenance_claim(&target.home)?;
        plan.apply(&claim)?;
        let needs_enrollment = plan
            .restore_bootstrap(&claim, Duration::from_secs(1), &CancelSignal::new())
            .await?;
        assert!(!needs_enrollment);

        let actual: serde_yaml::Value = serde_yaml::from_slice(&fs::read(&path)?)?;
        let python: serde_yaml::Value = serde_yaml::from_slice(&fs::read(expected)?)?;
        assert!(actual == python, "bootstrap differs from Python merge");
        assert_eq!(mode(&path)?, 0o600);
        let mut old_bytes = Vec::new();
        original.read_to_end(&mut old_bytes)?;
        assert!(
            old_bytes == DESTINATION_BOOTSTRAP,
            "bootstrap was overwritten in place"
        );
    }
    Ok(())
}

#[tokio::test]
async fn bootstrap_lock_contention_preserves_old_bytes() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let path = target.home.join("bootstrap.yaml");
    fs::write(&path, DESTINATION_BOOTSTRAP)?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    archive(
        &output,
        &[(
            EntryType::Regular,
            "gobby/bootstrap.yaml",
            0o644,
            ARCHIVED_BOOTSTRAP,
        )],
    )?;
    let claim = maintenance_claim(&target.home)?;
    let lock = try_exclusive_file_lock(&path)?.ok_or("fixture bootstrap lock was busy")?;
    let cancel = CancelSignal::new();
    let plan = UnpackPlan::prepare(&target.locations(), &output, false)?;
    let error = plan
        .restore_bootstrap(&claim, Duration::ZERO, &cancel)
        .await
        .expect_err("bootstrap restore must wait for the Python-compatible lock");
    assert!(error.to_string().contains("bootstrap.yaml lock"));
    assert!(fs::read(&path)? == DESTINATION_BOOTSTRAP);
    cancel.cancel();
    let interrupted = plan
        .restore_bootstrap(&claim, Duration::from_secs(1), &cancel)
        .await
        .expect_err("cancelled bootstrap restore must stop waiting")
        .to_string();
    assert!(interrupted.to_ascii_lowercase().contains("interrupt"));
    assert!(fs::read(&path)? == DESTINATION_BOOTSTRAP);
    drop(lock);
    Ok(())
}

#[test]
fn invalid_archived_bootstrap_refuses_before_any_write() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let path = target.home.join("bootstrap.yaml");
    fs::write(&path, DESTINATION_BOOTSTRAP)?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    let invalid_yaml = b"api_key: [fixture-parser-marker";
    for (restore_identity, contents, reason) in [
        (false, invalid_yaml.as_slice(), "bootstrap"),
        (true, ARCHIVED_BOOTSTRAP, "machine"),
    ] {
        archive(
            &output,
            &[(EntryType::Regular, "gobby/bootstrap.yaml", 0o600, contents)],
        )?;
        let error = UnpackPlan::prepare(&target.locations(), &output, restore_identity)
            .expect_err("invalid bootstrap restore must fail at preparation")
            .to_string();
        assert!(error.to_ascii_lowercase().contains(reason));
        assert!(!error.contains("fixture-parser-marker"));
        assert!(!error.contains("archive-fixture-key"));
        assert!(fs::read(&path)? == DESTINATION_BOOTSTRAP);
    }
    Ok(())
}

#[tokio::test]
async fn bootstrap_restore_can_publish_on_a_new_installation() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let path = target.home.join("bootstrap.yaml");
    assert!(!path.exists());
    archive(
        &output,
        &[(
            EntryType::Regular,
            "gobby/bootstrap.yaml",
            0o644,
            REMOTE_BOOTSTRAP,
        )],
    )?;
    let claim = maintenance_claim(&target.home)?;
    let plan = UnpackPlan::prepare(&target.locations(), &output, true)?;
    assert!(
        plan.restore_bootstrap(&claim, Duration::from_secs(1), &CancelSignal::new())
            .await?,
        "a restored remote node without a key needs enrollment"
    );
    let actual: serde_yaml::Value = serde_yaml::from_slice(&fs::read(&path)?)?;
    assert_eq!(actual["datastore_mode"].as_str(), Some("remote"));
    assert_eq!(mode(&path)?, 0o600);
    Ok(())
}

#[tokio::test]
async fn bootstrap_restore_refuses_remote_mode_during_pending_rotation() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let path = target.home.join("bootstrap.yaml");
    archive(
        &output,
        &[(
            EntryType::Regular,
            "gobby/bootstrap.yaml",
            0o600,
            REMOTE_BOOTSTRAP,
        )],
    )?;
    let claim = maintenance_claim(&target.home)?;
    let plan = UnpackPlan::prepare(&target.locations(), &output, false)?;
    fs::write(&path, DESTINATION_BOOTSTRAP)?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    let error = plan
        .restore_bootstrap(&claim, Duration::from_secs(1), &CancelSignal::new())
        .await
        .expect_err("a rotation staged after preparation still blocks remote publication")
        .to_string();
    assert!(error.contains("rotation"));
    assert!(!error.contains("pending-fixture"));
    assert!(!error.contains("previous-fixture"));
    assert!(fs::read(&path)? == DESTINATION_BOOTSTRAP);
    Ok(())
}

#[tokio::test]
async fn bootstrap_publication_refusal_preserves_the_previous_file() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    let path = target.home.join("bootstrap.yaml");
    let previous = target.home.join("bootstrap-before.yaml");
    fs::write(&path, DESTINATION_BOOTSTRAP)?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    archive(
        &output,
        &[(
            EntryType::Regular,
            "gobby/bootstrap.yaml",
            0o600,
            ARCHIVED_BOOTSTRAP,
        )],
    )?;
    let claim = maintenance_claim(&target.home)?;
    let plan = UnpackPlan::prepare(&target.locations(), &output, false)?;
    fs::rename(&path, &previous)?;
    symlink(&previous, &path)?;
    let error = plan
        .restore_bootstrap(&claim, Duration::from_secs(1), &CancelSignal::new())
        .await
        .expect_err("bootstrap publication must refuse a changed destination")
        .to_string();
    assert!(error.contains("bootstrap"));
    assert!(!error.contains("destination-fixture-key"));
    assert_eq!(fs::read_link(&path)?, previous);
    assert!(fs::read(&previous)? == DESTINATION_BOOTSTRAP);
    Ok(())
}

#[test]
fn unpack_refuses_misspelled_or_misplaced_bootstrap_control_members() -> TestResult {
    let target = Installation::new()?;
    let output = target.output();
    for (kind, name) in [
        (EntryType::Regular, "gobby/BOOTSTRAP.YAML"),
        (EntryType::Regular, "gobby/MACHINE_ID"),
        (EntryType::Regular, "gobby/.bootstrap.yaml.lock"),
        (EntryType::Directory, "gobby/bootstrap.yaml"),
        (EntryType::Regular, "gobby/bootstrap.yaml/extra"),
    ] {
        archive(&output, &[(kind, name, 0o600, b"")])?;
        let error = UnpackPlan::prepare(&target.locations(), &output, false)
            .expect_err("a malformed bootstrap control member must be refused");
        assert!(error.to_string().contains("control path"));
    }
    Ok(())
}

#[test]
fn archives_are_created_private() -> TestResult {
    let host = Installation::new()?;
    let output = host.output();
    let locations = host.locations();
    let claim = maintenance_claim(&host.home)?;
    for root in [&host.home, &host.files, &host.project_gobby] {
        let recursive_output = root.join("archive.tar.gz");
        assert!(PackArchive::create(&locations, &recursive_output, &claim).is_err());
        assert!(!recursive_output.exists());
    }
    fs::write(host.home.join("config"), b"fixture data")?;
    fs::write(&output, b"old output")?;
    let mut staged = PackArchive::create(&locations, &output, &claim)?;
    let mut stage = None;
    for entry in fs::read_dir(host.root.path())? {
        let path = entry?.path();
        if [&host.home, &host.files, &host.project, &output].contains(&&path) {
            continue;
        }
        assert!(
            stage.replace(path).is_none(),
            "multiple staging directories"
        );
    }
    let stage = stage.ok_or("expected private staging directory at creation")?;
    assert_eq!(mode(&stage)?, 0o700);
    let entries = fs::read_dir(&stage)?.collect::<Result<Vec<_>, _>>()?;
    let [private_file] = entries.as_slice() else {
        return Err("expected a single archive file in the staging directory".into());
    };
    assert_eq!(mode(&private_file.path())?, 0o600);
    assert_eq!(fs::read(&output)?, b"old output");

    symlink("config", host.home.join("linked"))?;
    let error = staged
        .append_home(Path::new("linked"))
        .expect_err("pack must name and refuse a symlink source");
    assert!(error.to_string().contains("linked"));
    drop(staged);
    assert!(!stage.exists());
    assert_eq!(fs::read(&output)?, b"old output");

    let mut staged = PackArchive::create(&locations, &output, &claim)?;
    staged.append_home(Path::new("config"))?;
    let cancel = CancelSignal::new();
    cancel.cancel();
    assert!(matches!(
        staged.publish_with_cancel(&cancel),
        Err(ArchiveError::FilesArchive(FilesArchiveError::Io(
            std::io::ErrorKind::Interrupted
        )))
    ));
    assert_eq!(fs::read(&output)?, b"old output");

    let mut staged = PackArchive::create(&locations, &output, &claim)?;
    staged.append_home(Path::new("config"))?;
    staged.publish()?;
    assert_eq!(mode(&output)?, 0o600);
    assert_ne!(fs::read(&output)?, b"old output");
    Ok(())
}

#[tokio::test]
async fn archived_key_waits_for_ordinary_restore_and_matching_machine_id() -> TestResult {
    for (apply_ordinary_files, machine_id) in [
        (false, Some(ARCHIVED_MACHINE_ID)),
        (
            true,
            Some(b"00000000-0000-4000-8000-000000000002\n".as_slice()),
        ),
        (true, None),
        (true, Some(ARCHIVED_MACHINE_ID)),
    ] {
        let target = Installation::new()?;
        let output = target.output();
        let bootstrap = target.home.join("bootstrap.yaml");
        let identity = target.home.join("machine_id");
        let ordinary = target.home.join("session_summaries/fixture.md");
        fs::write(&bootstrap, DESTINATION_BOOTSTRAP)?;
        fs::write(&identity, ARCHIVED_MACHINE_ID)?;
        archive(
            &output,
            &[
                (
                    EntryType::Regular,
                    "gobby/bootstrap.yaml",
                    0o600,
                    ARCHIVED_BOOTSTRAP,
                ),
                (
                    EntryType::Regular,
                    "gobby/machine_id",
                    0o600,
                    ARCHIVED_MACHINE_ID,
                ),
                (
                    EntryType::Regular,
                    "gobby/session_summaries/fixture.md",
                    0o600,
                    b"ordinary fixture\n",
                ),
            ],
        )?;
        let plan = UnpackPlan::prepare(&target.locations(), &output, true)?;
        let claim = maintenance_claim(&target.home)?;
        if apply_ordinary_files {
            plan.apply(&claim)?;
            assert_eq!(fs::read(&ordinary)?, b"ordinary fixture\n");
        } else {
            fs::create_dir_all(&ordinary)?;
            assert!(
                plan.apply(&claim).is_err(),
                "fixture ordinary restore must fail"
            );
        }
        if let Some(machine_id) = machine_id {
            fs::write(&identity, machine_id)?;
        } else {
            fs::remove_file(&identity)?;
        }

        let result = plan
            .restore_bootstrap(&claim, Duration::from_secs(1), &CancelSignal::new())
            .await;

        if apply_ordinary_files && machine_id == Some(ARCHIVED_MACHINE_ID) {
            result?;
            let published: serde_yaml::Value = serde_yaml::from_slice(&fs::read(&bootstrap)?)?;
            assert!(published["api_key"].as_str() == Some("archive-fixture-key"));
        } else {
            assert!(result.is_err(), "archived key was eligible for publication");
            assert!(
                fs::read(&bootstrap)? == DESTINATION_BOOTSTRAP,
                "bootstrap changed on refusal"
            );
        }
    }
    Ok(())
}
