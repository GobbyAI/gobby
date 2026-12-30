use std::fs;
use std::num::NonZeroU64;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::download::{
    DownloadError, fetch_limited, publisher_redirect_allowed, publisher_redirect_policy,
};
use super::{ReleaseError, ReleaseVerifier, VerifiedBundle};

const TARGET: &str = "Linux-x86_64";
const MEMBERS: [&str; 6] = ["gobby", "gdaemon", "gcode", "ghook", "gmcp", "gterm"];

#[test]
fn release_redirects_only_allow_one_https_asset_cdn_hop() -> anyhow::Result<()> {
    let origin = reqwest::Url::parse(
        "https://github.com/GobbyAI/gobby/releases/download/gdaemon-v1.2.3/SHA256SUMS",
    )?;
    let cdn =
        reqwest::Url::parse("https://release-assets.githubusercontent.com/asset?sig=fixture")?;
    assert!(publisher_redirect_allowed(
        std::slice::from_ref(&origin),
        &cdn
    ));

    for destination in [
        "https://unrelated.example/asset",
        "https://release-assets.githubusercontent.com.unrelated.example/asset",
        "http://release-assets.githubusercontent.com/asset",
        "https://release-assets.githubusercontent.com:8443/asset",
        "https://user@release-assets.githubusercontent.com/asset",
    ] {
        let destination = reqwest::Url::parse(destination)?;
        assert!(!publisher_redirect_allowed(
            std::slice::from_ref(&origin),
            &destination
        ));
    }
    let listing = reqwest::Url::parse("https://api.github.com/repos/GobbyAI/gobby/releases")?;
    assert!(!publisher_redirect_allowed(&[listing], &cdn));
    assert!(!publisher_redirect_allowed(&[origin, cdn.clone()], &cdn));
    Ok(())
}

#[tokio::test]
async fn release_download_enforces_status_and_body_limit() -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(publisher_redirect_policy())
        .timeout(Duration::from_secs(5))
        .build()?;
    let limit = NonZeroU64::new(4).unwrap();
    let exact =
        serve_release_body(&client, b"200 OK\r\nContent-Length: 4\r\n\r\nnode", limit).await?;
    assert_eq!(exact?, b"node");

    let oversized = serve_release_body(
        &client,
        b"200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nnode\r\n1\r\nx\r\n0\r\n\r\n",
        limit,
    )
    .await?;
    assert!(matches!(oversized, Err(DownloadError::BodyTooLarge { .. })));

    let unavailable = serve_release_body(
        &client,
        b"404 Not Found\r\nContent-Length: 0\r\n\r\n",
        limit,
    )
    .await?;
    assert!(matches!(unavailable, Err(DownloadError::HttpStatus { .. })));

    let redirect = serve_release_body(
        &client,
        b"302 Found\r\nLocation: http://127.0.0.1:1/refused\r\nContent-Length: 0\r\n\r\n",
        limit,
    )
    .await?;
    assert!(matches!(redirect, Err(DownloadError::Request(error)) if error.is_redirect()));
    Ok(())
}

async fn serve_release_body(
    client: &reqwest::Client,
    response: &[u8],
    limit: NonZeroU64,
) -> anyhow::Result<Result<Vec<u8>, DownloadError>> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let url = reqwest::Url::parse(&format!("http://{}/SHA256SUMS", listener.local_addr()?))?;
    let reply = async {
        let (socket, _) = listener.accept().await?;
        let mut socket = BufReader::new(socket);
        let mut header = String::new();
        while socket.read_line(&mut header).await? > 0 && header != "\r\n" {
            header.clear();
        }
        let socket = socket.get_mut();
        socket.write_all(b"HTTP/1.1 ").await?;
        socket.write_all(response).await?;
        socket.shutdown().await
    };
    let (response, sent) = tokio::join!(
        fetch_limited(client, url, limit),
        tokio::time::timeout(Duration::from_secs(5), reply)
    );
    sent??;
    Ok(response)
}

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
