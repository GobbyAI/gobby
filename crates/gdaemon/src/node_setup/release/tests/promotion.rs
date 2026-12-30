use std::{fs, os::unix::fs::MetadataExt};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Fixture, MEMBERS, TARGET};
use crate::node_setup::binaries::{BundleInstall, BundleInstallError, install_bundle};

fn identity(schema_version: u64) -> Value {
    json!({
        "runner_protocol": 1,
        "baseline_version": 1,
        "latest_version": schema_version,
        "baseline_checksum": "baseline",
        "latest_checksum": "latest",
        "assets_root_hash": "assets",
    })
}

fn executable_fixture(ghook_version: u64) -> Fixture {
    let mut fixture = Fixture::new();
    for member in MEMBERS {
        let version = if member == "ghook" { ghook_version } else { 2 };
        let mut script = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then\n  echo '{member} 1.2.3'\n  exit 0\nfi\n"
        );
        if ["gdaemon", "gcode", "ghook"].contains(&member) {
            script.push_str(&format!("printf '%s\\n' '{}'\n", identity(version)));
        }
        fs::write(fixture.directory.path().join(member), &script).unwrap();
        let digest = Sha256::digest(script.as_bytes());
        fixture.manifest["members"][TARGET][member] = json!(format!("{digest:x}"));
    }
    fixture.write_manifest();
    fixture
}

#[test]
fn installs_all_bundle_members_and_stamps_with_a_new_inode() {
    let fixture = executable_fixture(2);
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let destination = bin.join("gdaemon");
    fs::write(&destination, b"previous binary").unwrap();
    let original = fs::File::open(&destination).unwrap();

    let installed =
        install_bundle(&fixture.verifier, fixture.directory.path(), TARGET, &bin).unwrap();
    assert!(matches!(installed, BundleInstall::Promoted(_)));
    assert_ne!(
        original.metadata().unwrap().ino(),
        destination.metadata().unwrap().ino()
    );
    for member in MEMBERS {
        assert!(bin.join(member).is_file());
        assert!(
            !bin.join(format!(".{member}-release-identity.json"))
                .exists()
        );
    }
    let stamp = fs::read(bin.join(".gdaemon-schema-identity.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&stamp).unwrap(),
        identity(2)
    );
    assert_eq!(
        fs::read(bin.join(".node-release.json")).unwrap(),
        fixture.manifest_bytes()
    );
    assert!(matches!(
        install_bundle(&fixture.verifier, &bin, TARGET, &bin),
        Ok(BundleInstall::AlreadyInstalled)
    ));
}

#[test]
fn refuses_a_signed_mixed_identity_before_swapping_any_member() {
    let fixture = executable_fixture(3);
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("gdaemon"), b"previous binary").unwrap();

    let result = install_bundle(&fixture.verifier, fixture.directory.path(), TARGET, &bin);
    assert!(matches!(result, Err(BundleInstallError::Promotion(_))));
    assert_eq!(fs::read(bin.join("gdaemon")).unwrap(), b"previous binary");
    assert!(!bin.join("gobby").exists());
    assert!(!bin.join(".node-release.json").exists());
    assert!(!bin.join(".gdaemon-schema-identity.json").exists());
}

#[test]
fn reports_partial_promotion_when_a_member_lock_is_busy() {
    let fixture = executable_fixture(2);
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    let locks = bin.join(".locks");
    fs::create_dir_all(&locks).unwrap();
    let busy = fs::File::create(locks.join("gcode.lock")).unwrap();
    busy.try_lock().unwrap();

    let result = install_bundle(&fixture.verifier, fixture.directory.path(), TARGET, &bin);
    let Err(BundleInstallError::Promotion(failure)) = result else {
        panic!("expected promotion to stop at the busy member lock: {result:?}");
    };
    assert_eq!(failure.promoted, ["gdaemon"]);
    assert_eq!(
        failure.unpromoted,
        ["gcode", "ghook", "gmcp", "gterm", "gobby"]
    );
    assert!(bin.join("gdaemon").is_file());
    assert!(!bin.join("gcode").exists());
    assert!(!bin.join(".gdaemon-schema-identity.json").exists());
    assert!(!bin.join(".node-release.json").exists());
    assert!(matches!(
        install_bundle(&fixture.verifier, &bin, TARGET, &bin),
        Err(BundleInstallError::InstalledIncomplete { .. })
    ));
}
