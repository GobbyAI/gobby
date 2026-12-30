use std::fs;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

use super::{ReleaseError, ReleaseVerifier, VerifiedBundle};

const TARGET: &str = "Linux-x86_64";
const MEMBERS: [&str; 6] = ["gobby", "gdaemon", "gcode", "ghook", "gmcp", "gterm"];

struct Fixture {
    directory: TempDir,
    signing_key: Ed25519KeyPair,
    verifier: ReleaseVerifier,
    manifest: Value,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let signing_key = signing_key();
        let verifier = ReleaseVerifier::from_pem(&public_key_pem(&signing_key)).unwrap();
        let versions = MEMBERS.map(|member| (member.to_owned(), json!("1.2.3")));
        let digests = MEMBERS.map(|member| {
            fs::write(directory.path().join(member), member).unwrap();
            let digest = Sha256::digest(member.as_bytes());
            (member.to_owned(), json!(format!("{digest:x}")))
        });
        let manifest = json!({
            "release": "1.2.3",
            "contract": 4,
            "versions": Map::from_iter(versions),
            "members": { (TARGET): Map::from_iter(digests) },
            "future_field": true,
        });
        let fixture = Self {
            directory,
            signing_key,
            verifier,
            manifest,
        };
        fixture.write_manifest();
        fixture
    }

    fn manifest_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(&self.manifest).unwrap();
        bytes.push(b'\n');
        bytes
    }

    fn write_manifest(&self) {
        let bytes = self.manifest_bytes();
        let signature = self.signing_key.sign(&bytes);
        fs::write(self.directory.path().join("node-release.json"), bytes).unwrap();
        fs::write(
            self.directory.path().join("node-release.json.sig"),
            signature.as_ref(),
        )
        .unwrap();
    }

    fn verify(&self) -> Result<VerifiedBundle, ReleaseError> {
        self.verifier
            .verify_bundle_dir(self.directory.path(), TARGET)
    }
}

fn signing_key() -> Ed25519KeyPair {
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap()
}

fn public_key_pem(key: &Ed25519KeyPair) -> String {
    let mut der = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    der.extend_from_slice(key.public_key().as_ref());
    format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        STANDARD.encode(der)
    )
}

#[test]
fn embedded_release_key_parses() {
    assert!(ReleaseVerifier::embedded().is_ok());
}

#[test]
fn signature_verifies_only_the_signed_bytes() {
    let fixture = Fixture::new();
    let checksums = b"release checksum bytes\n";
    let signature = fixture.signing_key.sign(checksums);
    fixture
        .verifier
        .verify_signature(checksums, signature.as_ref())
        .unwrap();

    let other = ReleaseVerifier::from_pem(&public_key_pem(&signing_key())).unwrap();
    assert!(
        other
            .verify_signature(checksums, signature.as_ref())
            .is_err()
    );
    assert!(
        fixture
            .verifier
            .verify_signature(b"changed checksum bytes\n", signature.as_ref())
            .is_err()
    );
    assert!(ReleaseVerifier::from_pem("invalid PEM").is_err());
}

#[test]
fn verifies_bundle_members_and_preserves_signed_manifest_bytes() {
    let fixture = Fixture::new();
    let bundle = fixture.verify().unwrap();

    assert_eq!(bundle.manifest().release, "1.2.3");
    assert_eq!(bundle.manifest().contract, 4);
    assert_eq!(bundle.manifest().versions.len(), MEMBERS.len());
    assert_eq!(bundle.manifest_bytes(), fixture.manifest_bytes().as_slice());
}

#[test]
fn refuses_changed_manifest_before_using_member_paths() {
    let fixture = Fixture::new();
    fs::write(
        fixture.directory.path().join("node-release.json"),
        b"invalid JSON",
    )
    .unwrap();

    assert!(matches!(fixture.verify(), Err(ReleaseError::Signature)));
}

#[test]
fn refuses_missing_and_changed_bundle_members() {
    let fixture = Fixture::new();
    let directory = fixture.directory.path();
    fs::write(directory.join("gterm"), b"different executable").unwrap();
    assert!(matches!(
        fixture.verify(),
        Err(ReleaseError::MemberDigest { member }) if member == "gterm"
    ));

    fs::write(directory.join("gterm"), b"gterm").unwrap();
    fs::remove_file(directory.join("gmcp")).unwrap();
    let error = fixture.verify().err().unwrap();
    assert!(error.to_string().contains("gmcp"));
}

#[test]
fn refuses_unknown_target_and_incomplete_signed_member_set() {
    let mut fixture = Fixture::new();
    assert!(matches!(
        fixture
            .verifier
            .verify_bundle_dir(fixture.directory.path(), "Darwin-arm64"),
        Err(ReleaseError::MissingTarget { .. })
    ));

    fixture.manifest["members"][TARGET]
        .as_object_mut()
        .unwrap()
        .remove("gterm");
    fixture.write_manifest();
    let error = fixture.verify().err().unwrap();
    assert!(error.to_string().contains("gterm"));
}

#[cfg(unix)]
mod archive;

#[cfg(unix)]
mod promotion;

#[test]
fn refuses_local_manifest_over_configured_metadata_limit() {
    let mut fixture = Fixture::new();
    let manifest = fixture.manifest_bytes();
    let length = manifest.len() as u64;
    fixture.verifier = fixture.verifier.with_manifest_config(Some(&json!(length)));
    assert!(fixture.verify().is_ok());

    fs::remove_file(fixture.directory.path().join("node-release.json.sig")).unwrap();
    fixture.verifier = fixture
        .verifier
        .with_manifest_config(Some(&json!(length - 1)));
    assert!(matches!(
        fixture.verify(),
        Err(ReleaseError::ManifestTooLarge { limit }) if limit == length - 1
    ));
}

#[test]
fn configured_install_applies_the_registered_manifest_limit() {
    use gobby_core::config::NODE_RELEASE_MANIFEST_MAX_BYTES_KEY;

    use crate::node_setup::binaries::{BundleInstallError, install_configured_bundle};

    let fixture = Fixture::new();
    fs::remove_file(fixture.directory.path().join("node-release.json.sig")).unwrap();
    let config = Map::from_iter([(NODE_RELEASE_MANIFEST_MAX_BYTES_KEY.to_owned(), json!(32))]);
    let bin = fixture.directory.path().join("bin");
    let result = install_configured_bundle(fixture.directory.path(), TARGET, &bin, &config);
    assert!(matches!(
        result,
        Err(BundleInstallError::Bundle(ReleaseError::ManifestTooLarge {
            limit: 32
        }))
    ));
    assert!(!bin.exists());
}
