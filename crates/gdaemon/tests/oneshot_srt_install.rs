//! Operator entry point for acquiring a fresh or damaged SRT installation.

use anyhow::Result;
use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn runtime_root(home: &Path) -> PathBuf {
    home.join("tools/srt").join(SRT_VERSION)
}

fn assert_install_requires_npm(home: &Path) -> Result<()> {
    let bin = home.join("bin");
    fs::create_dir(&bin)?;
    let node = bin.join("node");
    fs::write(
        &node,
        "#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = --version ] || exit 64\nprintf 'v22.12.0\\n'\n",
    )?;
    fs::set_permissions(&node, fs::Permissions::from_mode(0o700))?;

    let output = Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("PATH", bin)
        .arg("srt-install")
        .output()?;

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("npm is required to install Gobby's managed SRT runtime"),
        "expected acquisition preflight, got {stderr}"
    );
    Ok(())
}

#[test]
fn fresh_install_enters_acquisition_without_publishing_an_incomplete_tree() -> Result<()> {
    let home = tempfile::tempdir()?;

    assert_install_requires_npm(home.path())?;

    assert!(!runtime_root(home.path()).exists());
    Ok(())
}

#[test]
fn broader_drift_falls_back_and_preserves_the_old_tree_on_failure() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = runtime_root(home.path());
    let package = root.join("node_modules/@anthropic-ai/sandbox-runtime/package.json");
    fs::create_dir_all(package.parent().expect("package has a parent"))?;
    let wrong_package = br#"{"name":"@anthropic-ai/sandbox-runtime","version":"0.0.0"}"#;
    fs::write(&package, wrong_package)?;
    fs::write(root.join("runner.mjs"), b"// previous runner\n")?;

    assert_install_requires_npm(home.path())?;

    assert_eq!(fs::read(package)?, wrong_package);
    assert_eq!(fs::read(root.join("runner.mjs"))?, b"// previous runner\n");
    Ok(())
}
