use std::path::{Path, PathBuf};

use super::{
    DependencyOptions, DependencyState, DependencyStatus, file_sha256, node_tools, read_json,
};
use crate::version_pins::{OCR_LAUNCHER_SHA256, OCR_NATIVE_SHA256, OCR_PACKAGE, OCR_VERSION};

/// Verify the npm installation without starting its launcher or native binary.
pub(super) fn status(options: &DependencyOptions) -> DependencyStatus {
    let Some(launcher) = node_tools::find(options, "ocr") else {
        return DependencyStatus {
            state: DependencyState::Missing,
            expected_version: Some(OCR_VERSION.to_owned()),
            error: Some(format!(
                "OCR is missing; requires =={OCR_VERSION}. Run `gobby install` to install it."
            )),
            ..DependencyStatus::default()
        };
    };
    let invalid = |reason: &str| DependencyStatus {
        path: Some(launcher.clone()),
        expected_version: Some(OCR_VERSION.to_owned()),
        error: Some(format!(
            "OCR at {} is invalid: {reason}; requires =={OCR_VERSION}. Run `gobby install` to repair it.",
            launcher.display()
        )),
        ..DependencyStatus::default()
    };
    let Some(package) = package_root(&launcher) else {
        return invalid(&format!("not the bin/ocr.js launcher of {OCR_PACKAGE}"));
    };
    let Some(metadata) = read_json(&package.join("package.json")) else {
        return invalid("package.json is unreadable");
    };
    let (Some(name), Some(version)) = (metadata["name"].as_str(), metadata["version"].as_str())
    else {
        return invalid("package.json is unreadable");
    };
    if name != OCR_PACKAGE {
        return invalid(&format!("package.json names {name}, not {OCR_PACKAGE}"));
    }
    if version != OCR_VERSION {
        let error = format!(
            "OCR is {version} at {}; requires =={OCR_VERSION}. Run `gobby install` to update it.",
            launcher.display()
        );
        return DependencyStatus {
            state: DependencyState::Outdated,
            installed_version: Some(version.to_owned()),
            expected_version: Some(OCR_VERSION.to_owned()),
            path: Some(launcher),
            error: Some(error),
            ..DependencyStatus::default()
        };
    }
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    let platform = format!("{os}-{arch}");
    let Some((_, digest)) = OCR_NATIVE_SHA256.iter().find(|(key, _)| *key == platform) else {
        return invalid(&format!("no pinned OCR build for {os}"));
    };
    if let Some(reason) = mismatch(package, &platform, OCR_LAUNCHER_SHA256, digest) {
        return invalid(&reason);
    }
    DependencyStatus {
        state: DependencyState::Healthy,
        installed_version: Some(version.to_owned()),
        expected_version: Some(OCR_VERSION.to_owned()),
        path: Some(launcher),
        ..DependencyStatus::default()
    }
}

fn package_root(launcher: &Path) -> Option<&Path> {
    let bin = launcher.parent()?;
    if launcher.file_name()? == "ocr.js" && bin.file_name()? == "bin" {
        return bin.parent();
    }
    None
}

fn mismatch(
    package: &Path,
    platform: &str,
    launcher_pins: &[(&str, &str)],
    native_digest: &str,
) -> Option<String> {
    for (relative, digest) in launcher_pins {
        if file_sha256(&package.join(relative)).as_deref() != Some(digest) {
            return Some(format!(
                "{relative} is missing or does not match the pinned OCR release"
            ));
        }
    }
    let Some(binary) = native_binary(package, platform) else {
        return Some(format!("no opencodereview binary for {platform}"));
    };
    (file_sha256(&binary).as_deref() != Some(native_digest))
        .then(|| format!("{} does not match the pinned OCR build", binary.display()))
}

fn native_binary(package: &Path, platform: &str) -> Option<PathBuf> {
    let relative = format!("ocr-{platform}/bin/opencodereview");
    [
        package.join("node_modules/@alibaba-group").join(&relative),
        package.parent()?.join(&relative),
        package.join("bin/opencodereview"),
    ]
    .into_iter()
    .find(|binary| binary.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_native_binary_is_reported_after_a_valid_launcher() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let package = root.path().join("ocr");
        let bin = package.join("bin");
        std::fs::create_dir_all(&bin)?;
        let launcher = bin.join("ocr.js");
        let binary = bin.join("opencodereview");
        std::fs::write(&launcher, b"pinned launcher")?;
        std::fs::write(&binary, b"pinned native binary")?;
        let launcher_digest = file_sha256(&launcher).expect("fixture launcher digest");
        let native_digest = file_sha256(&binary).expect("fixture native digest");
        let pins = [("bin/ocr.js", launcher_digest.as_str())];
        assert_eq!(mismatch(&package, "linux-x64", &pins, &native_digest), None);

        std::fs::write(&binary, b"replacement native binary")?;
        assert_eq!(
            mismatch(&package, "linux-x64", &pins, &native_digest),
            Some(format!(
                "{} does not match the pinned OCR build",
                binary.display()
            ))
        );
        std::fs::write(&launcher, b"replacement launcher")?;
        assert_eq!(
            mismatch(&package, "linux-x64", &pins, &native_digest).as_deref(),
            Some("bin/ocr.js is missing or does not match the pinned OCR release")
        );
        Ok(())
    }
}
