//! Pins for managed binaries and installer dependencies.

/// The minimum supported version and publication status of a managed binary.
pub struct ManagedBinaryPin {
    pub name: &'static str,
    pub version: &'static str,
    pub published: bool,
}

pub const MANAGED_BIN_VERSION_PINS: &[ManagedBinaryPin] = &[];

/// Whether the managed binary uses a published release.
pub fn is_published(_name: &str) -> bool {
    false
}

/// The pinned Impeccable npm release and the digest of its lockfile.
pub struct ImpeccableRelease {
    pub package: &'static str,
    pub version: &'static str,
    pub lockfile_sha256: &'static str,
}

pub const IMPECCABLE_RELEASE: ImpeccableRelease = ImpeccableRelease {
    package: "",
    version: "",
    lockfile_sha256: "",
};

pub const IMPECCABLE_NODE_MIN_VERSION: &str = "";
pub const OCR_PACKAGE: &str = "";
pub const OCR_VERSION: &str = "";
pub const OCR_LAUNCHER_SHA256: &[(&str, &str)] = &[];
pub const OCR_NATIVE_SHA256: &[(&str, &str)] = &[];

#[cfg(test)]
mod tests;
