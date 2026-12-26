use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use serde_json::Value;

use super::{DependencyOptions, DependencyState, DependencyStatus, is_executable, read_json};
use crate::version_pins::IMPECCABLE_RELEASE;

static LOCKFILE: LazyLock<Option<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../src/gobby/install/impeccable-package-lock.json"
    ))
    .ok()
});

pub(super) fn status(options: &DependencyOptions) -> DependencyStatus {
    let release = IMPECCABLE_RELEASE;
    let mut row = DependencyStatus {
        expected_version: Some(release.version.to_owned()),
        ..DependencyStatus::default()
    };
    if cfg!(windows) {
        row.state = DependencyState::Healthy;
        row.installed_version = Some("unsupported on native Windows".to_owned());
        return row;
    }

    let home = &options.gobby_home;
    let root = home.join("tools/impeccable");
    let pointer = root.join(release.version);
    if fs::symlink_metadata(&pointer).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) {
        row.state = DependencyState::Missing;
        row.error = Some(format!(
            "Impeccable is missing; requires =={}. Run `gobby install` to repair.",
            release.version
        ));
        return row;
    }
    let failure = if !valid_generation(&root, &pointer) {
        "managed Impeccable installation is corrupt"
    } else if !valid_activation(home, &pointer) {
        "managed Impeccable activation is incomplete"
    } else {
        row.state = DependencyState::Healthy;
        row.installed_version = Some(release.version.to_owned());
        row.path = Some(pointer);
        return row;
    };
    row.error = Some(format!(
        "Impeccable is invalid; requires =={}. Run `gobby install` to repair ({failure}).",
        release.version
    ));
    row
}

fn valid_generation(root: &Path, pointer: &Path) -> bool {
    let release = IMPECCABLE_RELEASE;
    if !pointer.is_symlink() {
        return false;
    }
    let (Ok(root), Ok(generation)) = (root.canonicalize(), pointer.canonicalize()) else {
        return false;
    };
    let prefix = format!("{}-generation-", release.version);
    if !generation.starts_with(&root)
        || !generation
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&prefix))
    {
        return false;
    }
    let Some(receipt) = read_json(&generation.join("receipt.json")) else {
        return false;
    };
    if receipt["package"].as_str() != Some(release.package)
        || receipt["version"].as_str() != Some(release.version)
        || receipt["lockfile_sha256"].as_str() != Some(release.lockfile_sha256)
    {
        return false;
    }
    let puppeteer = LOCKFILE
        .as_ref()
        .and_then(|lock| lock["packages"]["node_modules/puppeteer"]["version"].as_str());
    valid_package(&generation, release.package, release.version)
        && puppeteer.is_some_and(|version| valid_package(&generation, "puppeteer", version))
}

fn valid_package(generation: &Path, name: &str, version: &str) -> bool {
    let modules = generation.join("node_modules");
    let package = modules.join(name);
    let Some(manifest) = read_json(&package.join("package.json")) else {
        return false;
    };
    if manifest["version"].as_str() != Some(version)
        || (name == IMPECCABLE_RELEASE.package && manifest["name"].as_str() != Some(name))
    {
        return false;
    }
    let bin = &manifest["bin"];
    let Some(target) = bin.as_str().or_else(|| bin.get(name)?.as_str()) else {
        return false;
    };
    let executable = modules.join(".bin").join(name);
    let (Ok(resolved), Ok(expected)) = (
        executable.canonicalize(),
        package.join(target).canonicalize(),
    ) else {
        return false;
    };
    resolved.starts_with(generation) && resolved == expected && is_executable(&executable)
}

fn valid_activation(home: &Path, pointer: &Path) -> bool {
    let bin = home.join("bin");
    let launcher = bin.join("impeccable");
    let cache = home.join("cache/puppeteer");
    let executable = pointer.join("node_modules/.bin/impeccable");
    let (Some(cache), Some(executable)) = (cache.to_str(), executable.to_str()) else {
        return false;
    };
    let expected = format!(
        "#!/bin/sh\nexport PUPPETEER_CACHE_DIR={}\nexec {} \"$@\"\n",
        shell_quote(cache),
        shell_quote(executable)
    );
    !launcher.is_symlink()
        && is_executable(&launcher)
        && fs::read_to_string(&launcher).is_ok_and(|text| text == expected)
        && fs::read_to_string(bin.join(".impeccable-version"))
            .is_ok_and(|text| text.trim() == IMPECCABLE_RELEASE.version)
}

fn shell_quote(value: &str) -> String {
    if value.is_empty()
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        return format!("'{}'", value.replace('\'', "'\"'\"'"));
    }
    value.to_owned()
}
