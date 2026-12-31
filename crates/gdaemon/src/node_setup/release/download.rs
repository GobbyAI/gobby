//! Bounded HTTPS reads for the signed node release publisher.

use std::num::NonZeroU64;
use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode, Url, redirect::Policy};
use semver::Version;
use thiserror::Error;

use crate::nodes::release_target::ReleaseIndex;

use super::{
    BundleStageError, MANIFEST_NAME, NodeRelease, ReleaseError, ReleaseVerifier, SIGNATURE_BYTES,
    SIGNATURE_NAME, SignedArchive, VerifiedBundle, bundle_target,
};

const RELEASE_LIST: &str = "https://api.github.com/repos/GobbyAI/gobby/releases?per_page=100";
const RELEASE_ASSETS: &str = "https://github.com/GobbyAI/gobby/releases/download/";
const RELEASE_ASSET_PATH: &str = "/GobbyAI/gobby/releases/download/";
const RELEASE_ASSET_CDN: &str = "release-assets.githubusercontent.com";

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
    Request(#[source] reqwest::Error),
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

impl From<reqwest::Error> for DownloadError {
    fn from(error: reqwest::Error) -> Self {
        // GitHub's asset URLs can contain a signed download grant in the query.
        Self::Request(error.without_url())
    }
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
            .redirect(publisher_redirect_policy())
            .user_agent(concat!("gdaemon/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(policy.connect_timeout)
            .timeout(policy.request_timeout)
            .build()?;
        Ok(Self { client, policy })
    }

    /// Return published stable daemon tags in descending version order.
    pub async fn published_releases(&self) -> Result<ReleaseIndex, DownloadError> {
        let listing = self
            .fetch(
                Url::parse(RELEASE_LIST).expect("valid GitHub release list URL"),
                self.policy.metadata_bytes,
            )
            .await?;
        Ok(ReleaseIndex::from_json(&listing)?)
    }

    /// Verify the standalone signed manifest and match it to the requested release.
    pub async fn fetch_node_release(
        &self,
        verifier: &ReleaseVerifier,
        version: &Version,
    ) -> Result<NodeRelease, DownloadError> {
        let verifier_limit = NonZeroU64::new(verifier.manifest_max_bytes)
            .expect("the verifier requires a nonzero manifest limit");
        let manifest_limit = self.policy.metadata_bytes.min(verifier_limit);
        let manifest = self
            .fetch(asset_url(version, MANIFEST_NAME), manifest_limit)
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

pub(super) fn publisher_redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if publisher_redirect_allowed(attempt.previous(), attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("redirect outside the GitHub release asset CDN")
        }
    })
}

pub(super) fn publisher_redirect_allowed(previous: &[Url], destination: &Url) -> bool {
    let [origin] = previous else {
        return false;
    };
    // Metadata is served directly. Only a published asset may take one CDN hop.
    origin.scheme() == "https"
        && origin.host_str() == Some("github.com")
        && origin.path().starts_with(RELEASE_ASSET_PATH)
        && destination.scheme() == "https"
        && destination.host_str() == Some(RELEASE_ASSET_CDN)
        && destination.port().is_none()
        && destination.username().is_empty()
        && destination.password().is_none()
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
