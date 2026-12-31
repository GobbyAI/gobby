//! Selection of published node releases compatible with a hub.

use std::ops::AsyncFnMut;

use semver::Version;
use serde::Deserialize;

use crate::node_setup::release::{NodeRelease, ReleaseError};

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
struct ReleaseEntry {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

/// Released gdaemon versions, ordered newest first.
pub struct ReleaseIndex(Vec<Version>);

impl ReleaseIndex {
    /// Parse a release-list response whose body has already been size bounded.
    pub fn from_json(body: &[u8]) -> Result<Self, serde_json::Error> {
        let entries: Vec<ReleaseEntry> = serde_json::from_slice(body)?;
        let mut releases: Vec<_> = entries
            .into_iter()
            .filter(|entry| !entry.draft && !entry.prerelease)
            .filter_map(|entry| Version::parse(entry.tag_name.strip_prefix("gdaemon-v")?).ok())
            .filter(|version| version.pre.is_empty())
            .collect();
        releases.sort_unstable_by(|left, right| right.cmp(left));
        releases.dedup();
        Ok(Self(releases))
    }

    /// Select the newest eligible release. The loader authenticates the manifest
    /// before returning it. Missing or invalid manifests do not stop the search.
    pub async fn compatible_target(
        &self,
        hub_version: &Version,
        hub_contract: u64,
        mut fetch_manifest: impl AsyncFnMut(&Version) -> Result<NodeRelease, ReleaseError>,
    ) -> Option<Version> {
        for version in &self.0 {
            if version.cmp_precedence(hub_version).is_gt() {
                continue;
            }
            let Ok(manifest) = fetch_manifest(version).await else {
                continue;
            };
            if manifest.contract == hub_contract
                && Version::parse(&manifest.release).ok().as_ref() == Some(version)
            {
                return Some(version.clone());
            }
        }
        None
    }
}
