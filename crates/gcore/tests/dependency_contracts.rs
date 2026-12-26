//! The external programs that Gobby needs, against their pins.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use gobby_core::dependencies::{
    DependencyOptions, DependencyState, DependencyStatus, collect_dependency_report,
    required_dependency_errors,
};
use gobby_core::version_pins::{IMPECCABLE_RELEASE, OCR_PACKAGE, OCR_VERSION};
use tempfile::TempDir;

fn executable(path: &Path, script: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\n{script}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn fixture() -> Result<(TempDir, DependencyOptions)> {
    let temp = tempfile::tempdir()?;
    let bin = temp.path().join("bin");
    fs::create_dir(&bin)?;
    let options = DependencyOptions {
        gobby_home: temp.path().join("gobby"),
        search_path: bin.into_os_string(),
        managed_services: true,
        srt: None,
        include_ocr: false,
        deadline: None,
    };
    Ok((temp, options))
}

#[test]
fn required_errors_match_python() -> Result<()> {
    let (temp, mut options) = fixture()?;
    executable(&temp.path().join("bin/node"), "printf 'v22.11.9\\n'")?;
    executable(
        &temp.path().join("bin/docker"),
        "case \"$*\" in\n  'compose version --short') printf 'v2.6.9\\n';;\n  --version) printf 'Docker version 29.1.2, build test\\n';;\n  info) exit 1;;\n  *) exit 2;;\nesac",
    )?;

    let report = collect_dependency_report(&options);
    assert_eq!(
        required_dependency_errors(&report),
        [
            "Git is missing; detected version unavailable, requires >=2.38.0. Install Git 2.38.0 or newer and retry.".to_owned(),
            "Node.js is outdated; detected 22.11.9, requires >=22.12.0. Install Node.js 22.12.0 or newer and retry.".to_owned(),
            format!(
                "Impeccable is missing; requires =={}. Run `gobby install` to repair.",
                IMPECCABLE_RELEASE.version
            ),
            "Docker Compose is outdated; detected 2.6.9, requires >=2.7.0. Install Docker Compose 2.7.0 or newer and retry.".to_owned(),
        ]
    );
    assert!(!report.services.docker_running);
    assert_eq!(
        report.services.docker.installed_version.as_deref(),
        Some("29.1.2")
    );

    options.managed_services = false;
    let report = collect_dependency_report(&options);
    assert!(!report.required.contains_key("docker_compose"));
    assert_eq!(
        report.services.docker_compose.state,
        DependencyState::Healthy
    );
    Ok(())
}

#[test]
fn impeccable_off_its_pin_is_invalid() -> Result<()> {
    let (_temp, options) = fixture()?;
    let root = options.gobby_home.join("tools/impeccable");
    let version = IMPECCABLE_RELEASE.version;
    let pointer = root.join(version);
    let generation = root.join(format!("{version}-generation-123"));
    let modules = generation.join("node_modules");
    let lock: serde_json::Value = serde_json::from_str(include_str!(
        "../../../src/gobby/install/impeccable-package-lock.json"
    ))?;
    let puppeteer = lock["packages"]["node_modules/puppeteer"]["version"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("fixture lockfile has no Puppeteer version"))?;
    fs::create_dir_all(modules.join(".bin"))?;
    for (name, version) in [("impeccable", version), ("puppeteer", puppeteer)] {
        let package = modules.join(name);
        fs::create_dir(&package)?;
        fs::write(
            package.join("package.json"),
            serde_json::json!({"name": name, "version": version, "bin": "cli.js"}).to_string(),
        )?;
        executable(&package.join("cli.js"), "exit 0")?;
        symlink(package.join("cli.js"), modules.join(".bin").join(name))?;
    }
    fs::write(
        generation.join("receipt.json"),
        serde_json::json!({
            "package": IMPECCABLE_RELEASE.package,
            "version": version,
            "lockfile_sha256": IMPECCABLE_RELEASE.lockfile_sha256,
        })
        .to_string(),
    )?;
    symlink(&generation, &pointer)?;
    let host_bin = options.gobby_home.join("bin");
    fs::create_dir_all(&host_bin)?;
    executable(
        &host_bin.join("impeccable"),
        &format!(
            "export PUPPETEER_CACHE_DIR={}\nexec {} \"$@\"",
            options.gobby_home.join("cache/puppeteer").display(),
            pointer.join("node_modules/.bin/impeccable").display()
        ),
    )?;
    fs::write(host_bin.join(".impeccable-version"), version)?;

    let healthy = collect_dependency_report(&options);
    assert_eq!(
        healthy.required.get("impeccable").map(|row| row.state),
        Some(DependencyState::Healthy)
    );
    fs::write(
        modules.join("impeccable/package.json"),
        r#"{"name":"impeccable","version":"0.0.0","bin":"cli.js"}"#,
    )?;

    let report = collect_dependency_report(&options);
    let status = report.required.get("impeccable");
    assert_eq!(status.map(|row| row.state), Some(DependencyState::Invalid));
    let expected = format!(
        "Impeccable is invalid; requires =={}. Run `gobby install` to repair (managed Impeccable installation is corrupt).",
        IMPECCABLE_RELEASE.version
    );
    assert_eq!(
        status.and_then(|row| row.error.as_deref()),
        Some(expected.as_str())
    );
    Ok(())
}

#[test]
fn ocr_is_checked_without_running_it() -> Result<()> {
    let (temp, mut options) = fixture()?;
    let package = temp
        .path()
        .join("node_modules/@alibaba-group/open-code-review");
    fs::create_dir_all(package.join("bin"))?;
    fs::write(
        package.join("package.json"),
        serde_json::json!({"name": OCR_PACKAGE, "version": OCR_VERSION}).to_string(),
    )?;
    let launcher = package.join("bin/ocr.js");
    let marker = launcher.with_extension("js.ran");
    executable(&launcher, r#": > "$0.ran""#)?;
    symlink(&launcher, temp.path().join("bin/ocr"))?;

    let report = collect_dependency_report(&options);
    assert!(!report.required.contains_key("ocr"));
    options.include_ocr = true;
    let report = collect_dependency_report(&options);
    assert!(!marker.exists());
    let status = report.required.get("ocr");
    assert_eq!(status.map(|row| row.state), Some(DependencyState::Invalid));
    assert!(
        status
            .and_then(|row| row.error.as_deref())
            .is_some_and(|error| error.contains("does not match the pinned OCR release"))
    );
    Ok(())
}

#[test]
fn a_hung_probe_times_out() -> Result<()> {
    let (temp, mut options) = fixture()?;
    let git = temp.path().join("bin/git");
    executable(&git, ": > \"$0.started\"\nexec /bin/sleep 30")?;
    let start = Instant::now();
    options.deadline = Some(start + Duration::from_millis(750));

    let report = collect_dependency_report(&options);
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(report.timed_out, ["git"]);
    assert!(git.with_extension("started").is_file());
    assert_eq!(
        report.required.get("git").map(|row| row.state),
        Some(DependencyState::TimedOut)
    );
    Ok(())
}

#[test]
fn srt_status_comes_from_the_daemon_reader() -> Result<()> {
    let (_temp, mut options) = fixture()?;
    assert!(
        !collect_dependency_report(&options)
            .required
            .contains_key("srt")
    );
    let status = DependencyStatus {
        state: DependencyState::Unavailable,
        error: Some("SRT verifier unavailable".to_owned()),
        ..DependencyStatus::default()
    };
    options.srt = Some(serde_json::from_str(&serde_json::to_string(&status)?)?);
    let report = collect_dependency_report(&options);
    assert_eq!(report.required.get("srt"), Some(&status));
    assert!(
        required_dependency_errors(&report)
            .iter()
            .any(|error| error == "SRT verifier unavailable")
    );
    Ok(())
}
