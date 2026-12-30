use std::{fs, process::Command};

use sha2::{Digest as _, Sha256};

use super::{Fixture, MEMBERS, TARGET};
use crate::node_setup::release::{BundleStageError, ReleaseError, SignedArchive};

const ARCHIVE_NAME: &str = "gobby-node-Linux-x86_64.tar.gz";

fn package(fixture: &Fixture) -> Vec<u8> {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("gobby-node");
    fs::create_dir(&bundle).unwrap();
    for name in MEMBERS
        .into_iter()
        .chain(["node-release.json", "node-release.json.sig"])
    {
        fs::copy(fixture.directory.path().join(name), bundle.join(name)).unwrap();
    }
    let archive = root.path().join(ARCHIVE_NAME);
    let output = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(root.path())
        .arg("gobby-node")
        .output()
        .unwrap();
    assert!(output.status.success());
    fs::read(archive).unwrap()
}

#[test]
fn stages_only_a_verified_archive_and_preserves_executable_mode() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let archive = package(&fixture);
    let checksums = format!("{:x}  {ARCHIVE_NAME}\n", Sha256::digest(&archive));
    let signature = fixture.signing_key.sign(checksums.as_bytes());
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join(".staged-1.2.3");

    let bundle = fixture
        .verifier
        .stage_archive(
            SignedArchive {
                bytes: &archive,
                checksums: checksums.as_bytes(),
                signature: signature.as_ref(),
                decoded_limit: 1024 * 1024,
            },
            TARGET,
            "1.2.3",
            &destination,
        )
        .unwrap();
    assert_eq!(bundle.manifest().release, "1.2.3");
    assert_eq!(parent.path().read_dir().unwrap().count(), 1);
    let mode = destination
        .join("gdaemon")
        .metadata()
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    fixture
        .verifier
        .verify_bundle_dir(&destination, TARGET)
        .unwrap();
}

#[test]
fn refuses_bad_outer_signature_archive_hash_and_member_hash_without_leaving_stage() {
    let fixture = Fixture::new();
    fs::write(fixture.directory.path().join("gcode"), b"changed member").unwrap();
    let archive = package(&fixture);
    let checksums = format!("{:x}  {ARCHIVE_NAME}\n", Sha256::digest(&archive));
    let signature = fixture.signing_key.sign(checksums.as_bytes());
    let other_signature = fixture.signing_key.sign(b"other checksums");
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join(".staged-1.2.3");
    let stage = |bytes: &[u8], signature: &[u8]| {
        let result = fixture.verifier.stage_archive(
            SignedArchive {
                bytes,
                checksums: checksums.as_bytes(),
                signature,
                decoded_limit: 1024 * 1024,
            },
            TARGET,
            "1.2.3",
            &destination,
        );
        assert!(parent.path().read_dir().unwrap().next().is_none());
        result
    };

    assert!(matches!(
        stage(&archive, other_signature.as_ref()),
        Err(BundleStageError::Release(ReleaseError::Signature))
    ));
    assert!(matches!(
        stage(b"changed archive", signature.as_ref()),
        Err(BundleStageError::ArchiveDigest)
    ));
    assert!(matches!(
        stage(&archive, signature.as_ref()),
        Err(BundleStageError::Release(ReleaseError::MemberDigest {
            member: "gcode"
        }))
    ));
}
