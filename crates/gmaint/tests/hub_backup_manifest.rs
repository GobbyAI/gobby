//! The hub backup's manifest, integrity checks and targets.
#![cfg(unix)]

use std::{error::Error, fs, io, path::Path, process::Command};

use gobby_maintenance::hub_backup::{
    integrity::verify_artifacts,
    inventory::{archive_inventory, qdrant_points_digest, tar_stream_inventory},
    manifest::{ArtifactRecord, load_manifest, write_manifest},
};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn python_fixture(code: &str, paths: &[&Path]) -> TestResult<Vec<u8>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("uv")
        .args(["run", "--no-sync", "--offline", "python", "-I", "-c", code])
        .args(paths)
        .current_dir(root)
        .env("GOBBY_TEST_PROTECT", "1")
        .env_remove("DATABASE_URL")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .env_remove("GOBBY_HUB_REHEARSAL_PROFILE")
        .output()?;
    assert!(
        output.status.success(),
        "Python fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn manifest_document() -> Value {
    let mut stores = serde_json::Map::new();
    for store in ["postgres", "qdrant", "falkordb", "volumes", "files"] {
        stores.insert(
            store.to_owned(),
            json!({
                "archive_verified": {"verified": true, "method": "fixture", "timestamp": null},
                "restore_verified": {"verified": false, "method": null, "timestamp": null},
                "details": {"fixture": store},
            }),
        );
    }
    json!({
        "manifest_format": "gobby-hub-backup-manifest",
        "manifest_version": 3,
        "created_at": "2026-12-25T00:00:00+00:00",
        "gobby_version": "0.9.0",
        "source_identity": {
            "pg_system_identifier": "987654321",
            "database_name": "fixture",
            "database_oid": 16384,
        },
        "backup_starting_head": 7,
        "row_count_probes": {"fixture": 2},
        "artifacts": [{"name": "fixture", "path": "files/fixture.txt",
                       "size_bytes": 3, "sha256": "a".repeat(64)}],
        "stores": stores,
    })
}

#[test]
fn manifests_cross_both_ways() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?;
    let input = home.join("input.json");
    let python = home.join("python.json");
    let native = home.join("native.json");
    let expected = manifest_document();
    fs::write(&input, serde_json::to_vec(&expected)?)?;
    python_fixture(
        r#"
from pathlib import Path
from sys import argv
from gobby.cli.hub_backup._manifest import load_manifest, write_manifest
write_manifest(load_manifest(Path(argv[1])), Path(argv[2]))
"#,
        &[&input, &python],
    )?;

    let manifest = load_manifest(&python)?;
    write_manifest(&manifest, &native)?;
    let decoded = python_fixture(
        r#"
import json
from pathlib import Path
from sys import argv
from gobby.cli.hub_backup._manifest import load_manifest
print(json.dumps(load_manifest(Path(argv[1])).to_dict()))
"#,
        &[&native],
    )?;
    assert_eq!(serde_json::from_slice::<Value>(&decoded)?, expected);
    Ok(())
}

#[test]
fn unsafe_artifacts_are_refused() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?;
    let backup = home.join("backup");
    fs::create_dir_all(backup.join("files"))?;
    let file = backup.join("files/fixture.txt");
    fs::write(&file, b"abc")?;
    fs::write(home.join("outside.txt"), b"abc")?;
    let mut artifact = ArtifactRecord {
        name: "fixture".into(),
        path: "files/fixture.txt".into(),
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        size_bytes: 3,
    };
    verify_artifacts(&backup, std::slice::from_ref(&artifact))?;
    fs::write(&file, b"xyz")?;
    assert!(verify_artifacts(&backup, std::slice::from_ref(&artifact)).is_err());
    fs::write(&file, b"abc")?;

    artifact.path = "../outside.txt".into();
    assert!(verify_artifacts(&backup, std::slice::from_ref(&artifact)).is_err());

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(home.join("outside.txt"), backup.join("linked.txt"))?;
        artifact.path = "linked.txt".into();
        assert!(verify_artifacts(&backup, std::slice::from_ref(&artifact)).is_err());
        std::os::unix::fs::symlink(&home, backup.join("linked-parent"))?;
        artifact.path = "linked-parent/outside.txt".into();
        assert!(verify_artifacts(&backup, std::slice::from_ref(&artifact)).is_err());
        fs::hard_link(home.join("outside.txt"), backup.join("hardlink.txt"))?;
        artifact.path = "hardlink.txt".into();
        assert!(verify_artifacts(&backup, std::slice::from_ref(&artifact)).is_err());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn staged_backup_publishes_without_clobbering() -> TestResult {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    use gobby_maintenance::hub_backup::integrity::{
        create_staging_directory, open_exclusive_binary, publish_staged_backup,
    };

    let root = tempfile::tempdir()?;
    let output = root.path().canonicalize()?.join("nested/backup");
    let stage = create_staging_directory(&output)?;
    assert_eq!(stage.parent(), output.parent());
    assert_eq!(stage.metadata()?.permissions().mode() & 0o777, 0o700);
    let artifact = stage.join("fixture.txt");
    open_exclusive_binary(&artifact)?.write_all(b"fixture")?;
    assert_eq!(artifact.metadata()?.permissions().mode() & 0o777, 0o600);
    assert!(open_exclusive_binary(&artifact).is_err());
    fs::create_dir(&output)?;
    assert!(publish_staged_backup(&stage, &output).is_err());
    assert!(artifact.is_file());
    fs::remove_dir(&output)?;
    publish_staged_backup(&stage, &output)?;
    assert_eq!(fs::read(output.join("fixture.txt"))?, b"fixture");
    assert!(!stage.exists());
    Ok(())
}

#[test]
fn content_digests_match_python() -> TestResult {
    struct Bytewise<'a>(&'a [u8]);

    impl io::Read for Bytewise<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let length = output.len().min(1);
            io::Read::read(&mut self.0, &mut output[..length])
        }
    }

    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?;
    let archive = home.join("fixture.tar.gz");
    let input = home.join("points.json");
    let points = vec![
        json!({"id": 2, "payload": {"z": "🔑", "a": [1, true]}, "vector": [0.5, -0.0, 1e-7]}),
        json!({"id": "fixture-1", "payload": {"text": "café"}, "vector": {"named": [0.0, 3.5]}}),
        json!({"id": 3}),
        json!({
            "id": u64::MAX,
            "payload": {"min": i64::MIN, "max": i64::MAX, "wide": 9_007_199_254_740_993_u64},
            "vector": [f64::from_bits(1), f64::MIN_POSITIVE, f64::MAX, 1e-4, 1e16],
        }),
    ];
    fs::write(&input, serde_json::to_vec(&points)?)?;
    let reference = python_fixture(
        r#"
import io
import json
import tarfile
from pathlib import Path
from sys import argv
from gobby.cli.hub_backup._content import archive_inventory, qdrant_points_digest

path = Path(argv[1])
with tarfile.open(path, 'w:gz') as tar:
    folder = tarfile.TarInfo('./files/')
    folder.type = tarfile.DIRTYPE
    tar.addfile(folder)
    data = b'fixture content\n'
    entry = tarfile.TarInfo('./files/café.txt')
    entry.size = len(data)
    tar.addfile(entry, io.BytesIO(data))
print(json.dumps({
    'archive': archive_inventory(path, label='fixture').to_dict(),
    'points': qdrant_points_digest(json.loads(Path(argv[2]).read_text())),
}))
"#,
        &[&archive, &input],
    )?;
    let expected: Value = serde_json::from_slice(&reference)?;
    let inventory = archive_inventory(&archive, "fixture")?;
    assert_eq!(serde_json::to_value(&inventory)?, expected["archive"]);
    assert_eq!(
        tar_stream_inventory(Bytewise(&fs::read(&archive)?), "fixture")?,
        inventory
    );
    assert_eq!(qdrant_points_digest(&points)?, expected["points"]);
    Ok(())
}

#[cfg(unix)]
mod profiles {
    use std::{io, os::unix::fs::PermissionsExt};

    use gobby_maintenance::hub_backup::rehearsal::{
        RehearsalOptions, RehearsalProbe, load_rehearsal_profile,
    };

    use super::{Path, TestResult, Value, fs, json, python_fixture};

    struct FixtureProbe(Value);

    impl RehearsalProbe for FixtureProbe {
        fn inspect(&self, kind: &str, identity: &str) -> io::Result<Value> {
            self.0[kind]
                .get(identity)
                .cloned()
                .ok_or_else(|| io::Error::other("missing fixture inspection"))
        }

        fn volume_users(&self, volume: &str) -> io::Result<Vec<String>> {
            serde_json::from_value(self.0["users"][volume].clone()).map_err(io::Error::other)
        }

        fn postgres_system_identifier(&self, _database_url: &str) -> io::Result<String> {
            Ok("987654321".into())
        }

        fn pid_is_live(&self, _pid: u32) -> io::Result<bool> {
            Ok(false)
        }
    }

    fn profile_and_inspections(home: &Path) -> (Value, Value) {
        let run = "ecb7b773-3c92-4ecb-8d88-ac557347a989";
        let uid = rustix::process::getuid().as_raw();
        let mut profile = json!({
            "version": 1, "run_id": run, "owner_uid": uid, "gobby_home": home,
            "postgres_system_identifier": "987654321",
            "qdrant_url": "http://127.0.0.1:6339", "falkordb_url": "redis://127.0.0.1:16390",
            "services": {},
        });
        let mut records = json!({"container": {}, "volume": {}, "users": {}});
        for (digit, role, inner, outer, destination) in [
            ("1", "postgres", 5432, 60901, "/var/lib/postgresql"),
            ("2", "qdrant", 6333, 6339, "/qdrant/storage"),
            ("3", "falkordb", 6379, 16390, "/var/lib/falkordb/data"),
        ] {
            let id = digit.repeat(64);
            let name = format!("gobby-rehearsal-fixture-{role}");
            let volume = format!("{name}-data");
            let labels = json!({
                "ai.gobby.rehearsal.run_id": run,
                "ai.gobby.rehearsal.owner_uid": uid.to_string(),
                "ai.gobby.rehearsal.service": role,
            });
            profile["services"][role] = json!({
                "name": name, "container_id": id, "port": outer, "volume": volume,
            });
            records["container"][&id] = json!({
                "Id": id, "Name": format!("/{name}"), "Config": {"Labels": labels},
                "State": {"Running": true},
                "HostConfig": {"NetworkMode": "bridge", "Privileged": false,
                    "PortBindings": {(format!("{inner}/tcp")): [{
                        "HostIp": "127.0.0.1", "HostPort": outer.to_string(),
                    }]}},
                "Mounts": [{"Type": "volume", "Name": volume, "Destination": destination}],
            });
            records["volume"][&volume] = json!({
                "Name": volume, "Driver": "local", "Options": {}, "Labels": labels,
            });
            records["users"][&volume] = json!([id]);
        }
        (profile, records)
    }

    #[test]
    fn rehearsal_profiles_match_python() -> TestResult {
        let root = tempfile::tempdir()?;
        let operator = root.path().canonicalize()?;
        let home = operator.join("fixture-home");
        fs::create_dir(&home)?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let path = home.join("profile.json");
        let inspections = home.join("inspection-fixture.json");
        let (valid, records) = profile_and_inspections(&home);
        let scenarios = [
            ("valid", true),
            ("no-test-protection", false),
            ("profile-readable-by-others", false),
            ("wrong-owner", false),
            ("shared-port", false),
            ("remote-endpoint", false),
            ("misbound-loopback", false),
            ("shared-volume", false),
        ];
        for (case, accepted) in scenarios {
            let mut profile = valid.clone();
            let mut snapshot = records.clone();
            match case {
                "wrong-owner" => profile["owner_uid"] = json!(u64::MAX),
                "shared-port" => profile["services"]["postgres"]["port"] = json!(60892),
                "remote-endpoint" => profile["qdrant_url"] = json!("http://example.invalid:6339"),
                "misbound-loopback" => profile["qdrant_url"] = json!("http://[::1]:6339"),
                "shared-volume" => {
                    snapshot["users"]["gobby-rehearsal-fixture-falkordb-data"] =
                        json!(["3".repeat(64), "9".repeat(64)]);
                }
                _ => {}
            }
            fs::write(&path, serde_json::to_vec(&profile)?)?;
            let mode = if case == "profile-readable-by-others" {
                0o644
            } else {
                0o600
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            fs::write(&inspections, serde_json::to_vec(&snapshot)?)?;
            let protected = case != "no-test-protection";
            let oracle = python_fixture(
                r#"
import json
import os
from pathlib import Path
from sys import argv
from types import SimpleNamespace
from unittest.mock import patch
import click
from gobby.cli.hub_backup import rehearsal

profile = Path(argv[1])
inspect = json.loads(Path(argv[2]).read_text())
os.environ[rehearsal.PROFILE_ENV] = str(profile)
os.environ['GOBBY_HOME'] = str(profile.parent)
if not Path(argv[3]).is_file():
    os.environ.pop('GOBBY_TEST_PROTECT', None)
with patch.object(rehearsal, '_inspect', lambda kind, identity: inspect[kind][identity]), \
     patch.object(rehearsal, '_docker', lambda *args: SimpleNamespace(
         stdout='\n'.join(inspect['users'][args[-1].removeprefix('volume=')])
     )):
    try:
        answer = rehearsal.load_rehearsal_profile() is not None
    except click.ClickException:
        answer = False
print(json.dumps(answer))
"#,
                &[&path, &inspections, if protected { &path } else { &home }],
            )?;
            assert_eq!(serde_json::from_slice::<bool>(&oracle)?, accepted, "{case}");
            let native = load_rehearsal_profile(
                &RehearsalOptions {
                    path: Some(&path),
                    home: &home,
                    operator_home: &operator,
                    test_protect: protected,
                    require_running: true,
                    database_url: None,
                },
                &FixtureProbe(snapshot),
            );
            assert_eq!(matches!(native, Ok(Some(_))), accepted, "{case}");
        }
        Ok(())
    }
}
