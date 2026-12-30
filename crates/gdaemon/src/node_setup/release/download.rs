//! Bounded HTTPS reads for the signed node release publisher.

use std::num::NonZeroU64;
use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode, Url};
use semver::Version;
use serde::Deserialize;
use thiserror::Error;

use super::{
    BundleStageError, MANIFEST_NAME, NodeRelease, ReleaseError, ReleaseVerifier, SIGNATURE_BYTES,
    SIGNATURE_NAME, SignedArchive, VerifiedBundle, bundle_target,
};

const RELEASE_LIST: &str = "https://api.github.com/repos/GobbyAI/gobby/releases?per_page=100";
const RELEASE_ASSETS: &str = "https://github.com/GobbyAI/gobby/releases/download/";

/// Limits supplied by the caller's active configuration.
pub struct DownloadPolicy {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub metadata_bytes: NonZeroU64,
    pub archive_bytes: NonZeroU64,
    pub decoded_bytes: NonZeroU64,
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("invalid release download timeouts")]
    InvalidTimeout,
    #[error("release request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("release request returned HTTP {status}")]
    HttpStatus { status: StatusCode },
    #[error("release response exceeds the {limit}-byte limit")]
    BodyTooLarge { limit: u64 },
    #[error("decode release list: {0}")]
    ReleaseList(#[from] serde_json::Error),
    #[error("the signed release manifest names {actual}, expected {expected}")]
    ReleaseVersion { actual: String, expected: String },
    #[error("no node release bundle exists for this platform")]
    UnsupportedTarget,
    #[error(transparent)]
    Verification(#[from] ReleaseError),
}

/// Downloader for the official publisher. Callers still verify and stage before promotion.
pub struct ReleaseClient {
    client: Client,
    policy: DownloadPolicy,
}

/// A bounded archive and its signed checksums awaiting verified staging.
pub struct DownloadedBundle {
    archive: Vec<u8>,
    checksums: Vec<u8>,
    signature: Vec<u8>,
    target: &'static str,
    release: String,
    decoded_bytes: NonZeroU64,
}

#[derive(Deserialize)]
struct PublishedRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

impl ReleaseClient {
    pub fn new(policy: DownloadPolicy) -> Result<Self, DownloadError> {
        let now = Instant::now();
        if policy.connect_timeout.is_zero()
            || policy.request_timeout.is_zero()
            || now.checked_add(policy.connect_timeout).is_none()
            || now.checked_add(policy.request_timeout).is_none()
        {
            return Err(DownloadError::InvalidTimeout);
        }
        let client = Client::builder()
            .https_only(true)
            .user_agent(concat!("gdaemon/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(policy.connect_timeout)
            .timeout(policy.request_timeout)
            .build()?;
        Ok(Self { client, policy })
    }

    /// Return published stable daemon tags in descending version order.
    pub async fn published_releases(&self) -> Result<Vec<Version>, DownloadError> {
        let listing = self
            .fetch(
                Url::parse(RELEASE_LIST).expect("valid GitHub release list URL"),
                self.policy.metadata_bytes,
            )
            .await?;
        let releases: Vec<PublishedRelease> = serde_json::from_slice(&listing)?;
        let mut versions: Vec<_> = releases
            .iter()
            .filter(|release| !release.draft && !release.prerelease)
            .filter_map(|release| Version::parse(release.tag_name.strip_prefix("gdaemon-v")?).ok())
            .filter(|version| version.pre.is_empty())
            .collect();
        versions.sort_unstable_by(|left, right| right.cmp(left));
        versions.dedup();
        Ok(versions)
    }

    /// Verify the standalone signed manifest and match it to the requested release.
    pub async fn fetch_node_release(
        &self,
        verifier: &ReleaseVerifier,
        version: &Version,
    ) -> Result<NodeRelease, DownloadError> {
        let manifest = self
            .fetch(
                asset_url(version, MANIFEST_NAME),
                self.policy.metadata_bytes,
            )
            .await?;
        let signature = self
            .fetch(asset_url(version, SIGNATURE_NAME), signature_limit())
            .await?;
        let manifest = verifier.verify_manifest(&manifest, &signature)?;
        let expected = version.to_string();
        if manifest.release != expected {
            return Err(DownloadError::ReleaseVersion {
                actual: manifest.release,
                expected,
            });
        }
        Ok(manifest)
    }

    /// Fetch official checksums before the archive for the running platform.
    pub async fn fetch_bundle(
        &self,
        verifier: &ReleaseVerifier,
        version: &Version,
    ) -> Result<DownloadedBundle, DownloadError> {
        let target = bundle_target().ok_or(DownloadError::UnsupportedTarget)?;
        let checksums = self
            .fetch(asset_url(version, "SHA256SUMS"), self.policy.metadata_bytes)
            .await?;
        let signature = self
            .fetch(asset_url(version, "SHA256SUMS.sig"), signature_limit())
            .await?;
        verifier.verify_signature(&checksums, &signature)?;
        let asset = format!("gobby-node-{target}.tar.gz");
        let archive = self
            .fetch(asset_url(version, &asset), self.policy.archive_bytes)
            .await?;
        Ok(DownloadedBundle {
            archive,
            checksums,
            signature,
            target,
            release: version.to_string(),
            decoded_bytes: self.policy.decoded_bytes,
        })
    }

    async fn fetch(&self, url: Url, limit: NonZeroU64) -> Result<Vec<u8>, DownloadError> {
        fetch_limited(&self.client, url, limit).await
    }
}

impl DownloadedBundle {
    /// Verify and extract before publishing the destination. Call from a blocking context.
    pub fn stage(
        self,
        verifier: &ReleaseVerifier,
        destination: &Path,
    ) -> Result<VerifiedBundle, BundleStageError> {
        verifier.stage_archive(
            SignedArchive {
                bytes: &self.archive,
                checksums: &self.checksums,
                signature: &self.signature,
                decoded_limit: self.decoded_bytes.get(),
            },
            self.target,
            &self.release,
            destination,
        )
    }
}

fn asset_url(version: &Version, asset: &str) -> Url {
    let mut url = Url::parse(RELEASE_ASSETS).expect("valid GitHub release download URL");
    url.path_segments_mut()
        .expect("GitHub release URL has path segments")
        .pop_if_empty()
        .push(&format!("gdaemon-v{version}"))
        .push(asset);
    url
}

fn signature_limit() -> NonZeroU64 {
    NonZeroU64::new(SIGNATURE_BYTES).expect("Ed25519 signatures have nonzero length")
}

pub(super) async fn fetch_limited(
    client: &Client,
    url: Url,
    limit: NonZeroU64,
) -> Result<Vec<u8>, DownloadError> {
    let mut response = client.get(url).send().await?;
    if response.status() != StatusCode::OK {
        return Err(DownloadError::HttpStatus {
            status: response.status(),
        });
    }
    let limit = limit.get();
    if response.content_length().is_some_and(|size| size > limit) {
        return Err(DownloadError::BodyTooLarge { limit });
    }
    let mut remaining = limit;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or(DownloadError::BodyTooLarge { limit })?;
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
