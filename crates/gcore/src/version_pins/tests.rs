use super::*;
use std::{fs, path::Path};

#[test]
fn managed_version_floors_match_the_port_oracle() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src/gobby/install/version_pins.py");
    let oracle = fs::read_to_string(path).expect("read the checkout's Python pin file");
    let (_, declaration) = oracle
        .split_once("MANAGED_BIN_VERSION_PINS:")
        .expect("managed pin declaration");
    let (_, body) = declaration.split_once('{').expect("open managed pin map");
    let (entries, _) = body.split_once('}').expect("close managed pin map");
    let expected: Vec<_> = entries
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (name, version) = line.split_once(':').expect("managed pin key and value");
            (
                name.trim().trim_matches('"'),
                version.trim().trim_end_matches(',').trim_matches('"'),
            )
        })
        .collect();
    assert!(!expected.is_empty(), "the Python pin map has no entries");
    let pins = MANAGED_BIN_VERSION_PINS
        .iter()
        .map(|pin| (pin.name, pin.version))
        .collect::<Vec<_>>();
    assert_eq!(pins, expected);
}

#[test]
fn publication_classification_includes_unknown_names() {
    let names = [
        "gcode", "gdaemon", "ghook", "gterm", "gclient", "gmcp", "other",
    ];
    assert_eq!(
        names.map(is_published),
        [true, true, true, false, false, false, true],
    );
}

#[test]
fn impeccable_pin_covers_release_provenance_and_node_floor() {
    assert_eq!(
        (
            IMPECCABLE_RELEASE.package,
            IMPECCABLE_RELEASE.version,
            IMPECCABLE_RELEASE.lockfile_sha256,
            IMPECCABLE_NODE_MIN_VERSION,
        ),
        (
            "impeccable",
            "3.5.0",
            "a0aa57fb46ee4cbeb348e60f55df54c76eacc16fc8acc163a2b58c6b686d7ed6",
            "22.12.0",
        ),
    );
}

#[test]
fn ocr_launcher_pins_cover_every_file_the_launcher_runs() {
    assert_eq!(
        (OCR_PACKAGE, OCR_VERSION, OCR_LAUNCHER_SHA256),
        (
            "@alibaba-group/open-code-review",
            "1.13.5",
            &[
                (
                    "package.json",
                    "81bdad965e1a3781ca63a96e4d49712f4d812e924c6564461acd4e05b571873b"
                ),
                (
                    "bin/ocr.js",
                    "7668ea8933d987357da1e1815bd9bc32739a8ed57b53a033df47a3164d13e502"
                ),
                (
                    "scripts/install.js",
                    "6397a105ddfdab65bb6740f827962989f49a3f9b0807ef950c620479310bad2b"
                ),
                (
                    "scripts/platform.js",
                    "19ad16acdba0fdd204ba2a8deb2651576907c070eb69c859dfbabad2c37ee3bb"
                ),
                (
                    "scripts/update.js",
                    "62bf6d5d3076d775a681bffd65f1c556b759b59695bbc7fb4431e8df0b184cc5"
                ),
                (
                    "scripts/version.js",
                    "51cd30899641cca504e68d876005e922d6a6ac6a065c3b41a91f201aedd23bac"
                ),
            ][..],
        ),
    );
}

#[test]
fn ocr_native_binary_pins_cover_the_shipped_platform_arch_pairs() {
    assert_eq!(
        OCR_NATIVE_SHA256,
        [
            (
                "darwin-arm64",
                "539e7b6477b676b38f07038751ee3660d96e23d5a4a86c219a0fc33b77efb13d"
            ),
            (
                "darwin-x64",
                "521676efd8189f595f03162a3e6d584f99f95be0e1f6285e96ea6da590cd4446"
            ),
            (
                "linux-arm64",
                "fe10babbd1e30c6fad2b3d33381de034c6b1bc67ed046e15f18782ad22e0d8ad"
            ),
            (
                "linux-x64",
                "f9d918dd8b461719be975430e0f7396b4e642b465ffa490d651ace0d8c989171"
            ),
        ],
    );
}
