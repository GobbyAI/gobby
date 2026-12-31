//! Local node bundle installation, before services or provider configuration.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gobby_core::config::NODE_RELEASE_MANIFEST_MAX_BYTES_KEY;
use gobby_core::installed_set::promotion::bundle::{
    BundlePromotion, promote_verified_node_bundle, validate_installed_node_bundle,
};
use gobby_core::installed_set::promotion::swap::SwapFailure;
use thiserror::Error;

use super::release::{BUNDLE_MEMBERS, ReleaseError, ReleaseVerifier};

#[derive(Debug)]
pub enum BundleInstall {
    AlreadyInstalled,
    /// Warnings from the shared promotion core after all members were promoted.
    Promoted(Vec<String>),
}

#[derive(Debug, Error)]
pub enum BundleInstallError {
    #[error("could not prepare node bundle directory {path}: {source}")]
    Directory {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("install runs from a published node bundle: {0}")]
    Bundle(#[from] ReleaseError),
    #[error(
        "installed node bundle is incomplete ({cause}); re-run install from a published node bundle"
    )]
    InstalledIncomplete { cause: String },
    #[error(transparent)]
    Promotion(Box<BundlePromotionFailure>),
}

impl From<BundlePromotionFailure> for BundleInstallError {
    fn from(failure: BundlePromotionFailure) -> Self {
        Self::Promotion(Box::new(failure))
    }
}

#[derive(Debug, Error)]
#[error("{cause}; promoted {promoted:?}; unpromoted {unpromoted:?}")]
pub struct BundlePromotionFailure {
    pub promoted: Vec<&'static str>,
    pub unpromoted: Vec<&'static str>,
    pub warnings: Vec<String>,
    #[source]
    pub cause: SwapFailure,
}

/// Install from a bundle using the operator runtime configuration supplied by the command.
pub fn install_configured_bundle(
    source_dir: &Path,
    target: &str,
    bin_dir: &Path,
    active_values: &serde_json::Map<String, serde_json::Value>,
) -> Result<BundleInstall, BundleInstallError> {
    let verifier = ReleaseVerifier::embedded()?
        .with_manifest_config(active_values.get(NODE_RELEASE_MANIFEST_MAX_BYTES_KEY));
    install_bundle(&verifier, source_dir, target, bin_dir)
}

/// Install from an extracted bundle directory or skip when the executable already
/// runs from the installed bin directory. The supplied target comes from the node.
pub fn install_bundle(
    verifier: &ReleaseVerifier,
    source_dir: &Path,
    target: &str,
    bin_dir: &Path,
) -> Result<BundleInstall, BundleInstallError> {
    let source_dir = source_dir
        .canonicalize()
        .map_err(|source| directory_error(source_dir, source))?;
    match bin_dir.canonicalize() {
        Ok(path) if source_dir == path => {
            let incomplete = |cause| BundleInstallError::InstalledIncomplete { cause };
            let manifest = verifier
                .read_installed_manifest(&path.join(".node-release.json"))
                .map_err(|error| incomplete(error.to_string()))?;
            validate_installed_node_bundle(&path, &manifest.versions)
                .map_err(|error| incomplete(error.to_string()))?;
            return Ok(BundleInstall::AlreadyInstalled);
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(directory_error(bin_dir, error)),
    }
    let verified = verifier.verify_bundle_dir(&source_dir, target)?;
    let manifest = verified.manifest();
    let digests = manifest
        .members
        .get(target)
        .ok_or_else(|| ReleaseError::MissingTarget {
            target: target.to_owned(),
        })?;
    fs::create_dir_all(bin_dir).map_err(|source| directory_error(bin_dir, source))?;
    let report = promote_verified_node_bundle(BundlePromotion {
        source_dir: &source_dir,
        bin_dir,
        versions: &manifest.versions,
        digests,
        manifest_bytes: verified.manifest_bytes(),
    });
    if let Some(cause) = report.failure {
        let unpromoted = BUNDLE_MEMBERS
            .into_iter()
            .filter(|name| !report.promoted.contains(name))
            .collect();
        return Err(BundlePromotionFailure {
            promoted: report.promoted,
            unpromoted,
            warnings: report.warnings,
            cause,
        }
        .into());
    }
    Ok(BundleInstall::Promoted(report.warnings))
}

fn directory_error(path: &Path, source: io::Error) -> BundleInstallError {
    BundleInstallError::Directory {
        path: path.to_owned(),
        source,
    }
}
