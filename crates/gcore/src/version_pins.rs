//! Pins for managed binaries and installer dependencies.

/// The minimum supported version and publication status of a managed binary.
pub struct ManagedBinaryPin {
    pub name: &'static str,
    pub version: &'static str,
    pub published: bool,
}

/// Shipped helper floors. Update these with the Python pins at cutover while both exist.
pub const MANAGED_BIN_VERSION_PINS: &[ManagedBinaryPin] = &[
    ManagedBinaryPin {
        name: "ghook",
        version: "0.9.111",
        published: true,
    },
    ManagedBinaryPin {
        name: "gcode",
        version: "1.9.148",
        published: true,
    },
    ManagedBinaryPin {
        name: "gdaemon",
        version: "0.4.200",
        published: true,
    },
    ManagedBinaryPin {
        name: "gterm",
        version: "0.1.56",
        published: false,
    },
    ManagedBinaryPin {
        name: "gclient",
        version: "0.1.171",
        published: false,
    },
    ManagedBinaryPin {
        name: "gmcp",
        version: "0.1.75",
        published: false,
    },
];

/// Whether the managed binary uses a published release.
/// Unknown names retain the Python publication helper's default of `true`.
pub fn is_published(name: &str) -> bool {
    MANAGED_BIN_VERSION_PINS
        .iter()
        .find(|pin| pin.name == name)
        .is_none_or(|pin| pin.published)
}

/// The pinned Impeccable npm release and the digest of its lockfile.
pub struct ImpeccableRelease {
    pub package: &'static str,
    pub version: &'static str,
    pub lockfile_sha256: &'static str,
}

pub const IMPECCABLE_RELEASE: ImpeccableRelease = ImpeccableRelease {
    package: "impeccable",
    version: "3.5.0",
    lockfile_sha256: "a0aa57fb46ee4cbeb348e60f55df54c76eacc16fc8acc163a2b58c6b686d7ed6",
};

pub const IMPECCABLE_NODE_MIN_VERSION: &str = "22.12.0";
pub const OCR_PACKAGE: &str = "@alibaba-group/open-code-review";
pub const OCR_VERSION: &str = "1.13.5";

/// Relative launcher paths and SHA-256 digests from the pinned npm release.
pub const OCR_LAUNCHER_SHA256: &[(&str, &str)] = &[
    (
        "package.json",
        "81bdad965e1a3781ca63a96e4d49712f4d812e924c6564461acd4e05b571873b",
    ),
    (
        "bin/ocr.js",
        "7668ea8933d987357da1e1815bd9bc32739a8ed57b53a033df47a3164d13e502",
    ),
    (
        "scripts/install.js",
        "6397a105ddfdab65bb6740f827962989f49a3f9b0807ef950c620479310bad2b",
    ),
    (
        "scripts/platform.js",
        "19ad16acdba0fdd204ba2a8deb2651576907c070eb69c859dfbabad2c37ee3bb",
    ),
    (
        "scripts/update.js",
        "62bf6d5d3076d775a681bffd65f1c556b759b59695bbc7fb4431e8df0b184cc5",
    ),
    (
        "scripts/version.js",
        "51cd30899641cca504e68d876005e922d6a6ac6a065c3b41a91f201aedd23bac",
    ),
];

/// Node `platform-arch` keys and SHA-256 digests of their native OCR binaries.
pub const OCR_NATIVE_SHA256: &[(&str, &str)] = &[
    (
        "darwin-arm64",
        "539e7b6477b676b38f07038751ee3660d96e23d5a4a86c219a0fc33b77efb13d",
    ),
    (
        "darwin-x64",
        "521676efd8189f595f03162a3e6d584f99f95be0e1f6285e96ea6da590cd4446",
    ),
    (
        "linux-arm64",
        "fe10babbd1e30c6fad2b3d33381de034c6b1bc67ed046e15f18782ad22e0d8ad",
    ),
    (
        "linux-x64",
        "f9d918dd8b461719be975430e0f7396b4e642b465ffa490d651ace0d8c989171",
    ),
];

#[cfg(test)]
mod tests;
