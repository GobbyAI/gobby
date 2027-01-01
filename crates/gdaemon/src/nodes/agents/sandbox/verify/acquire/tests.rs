use flate2::read::GzDecoder;
use std::io::Read;
use std::os::unix::fs::MetadataExt;

use super::super::PROXY_PATCHES;
use super::*;

const UPSTREAM_PROXIES: [&[u8]; 4] = [
    include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/srt/http-proxy-0.0.79.js.gz"
    )),
    include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/srt/mux-proxy-0.0.79.js.gz"
    )),
    include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/srt/macos-sandbox-utils-0.0.79.js.gz"
    )),
    include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/srt/which-0.0.79.js.gz"
    )),
];

struct Home(tempfile::TempDir);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = remove_tree(self.0.path());
    }
}

fn stage_package(staging: &Path) -> Result<()> {
    let package = staging.join("node_modules").join(SRT_RELEASE.package);
    fs::create_dir_all(&package)?;
    fs::write(
        package.join("package.json"),
        serde_json::to_vec(&json!({"name": SRT_RELEASE.package, "version": SRT_RELEASE.version}))?,
    )?;
    for ((relative, _), fixture) in PROXY_PATCHES.iter().zip(UPSTREAM_PROXIES) {
        let target = staging.join(relative);
        fs::create_dir_all(target.parent().context("fixture has no parent")?)?;
        let mut content = Vec::new();
        GzDecoder::new(fixture).read_to_end(&mut content)?;
        fs::write(target, content)?;
    }
    Ok(())
}

#[test]
fn staged_acquisition_publishes_a_verified_tree_and_replaces_broader_drift() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    let node = Path::new("/fixture/node");
    stage_and_promote(&root, &previous, node, stage_package)?;
    verify_tree(&root)?;
    let package = root
        .join("node_modules")
        .join(SRT_RELEASE.package)
        .join("package.json");
    fs::set_permissions(&package, fs::Permissions::from_mode(0o600))?;
    fs::write(package, b"{}")?;

    stage_and_promote(&root, &previous, node, stage_package)?;

    verify_tree(&root)?;
    assert!(!previous.exists());
    assert_eq!(fs::read_dir(home.0.path())?.count(), 1);
    Ok(())
}

/// The test starts itself again so the installer reads a fixture `PATH`. No npm is on that path,
/// so a failure to reuse the tree cannot reach a download.
#[test]
fn verified_tree_is_reused_with_a_group_writable_homebrew_node() -> Result<()> {
    const CHILD_HOME: &str = "GOBBY_TEST_SRT_VERIFIED_HOME";
    const NAME: &str = "nodes::agents::sandbox::verify::acquire::tests::verified_tree_is_reused_with_a_group_writable_homebrew_node";
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        install_srt(Path::new(&home))?;
        return Ok(());
    }
    let home = Home(tempfile::tempdir()?);
    let root = install_root(home.0.path());
    fs::create_dir_all(root.parent().context("install root has no parent")?)?;
    let previous = root.with_file_name(format!(".{}.previous", SRT_RELEASE.version));
    stage_and_promote(&root, &previous, Path::new("/fixture/node"), stage_package)?;
    let inode = fs::metadata(&root)?.ino();
    let cellar = home.0.path().join("Cellar");
    let bin = home.0.path().join("bin");
    fs::create_dir(&cellar)?;
    fs::create_dir(&bin)?;
    let node = cellar.join("node");
    fs::write(&node, "#!/bin/sh\nprintf 'v22.12.0\\n'\n")?;
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755))?;
    std::os::unix::fs::symlink("../Cellar/node", bin.join("node"))?;
    for directory in [&cellar, &bin] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o775))?;
    }

    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", NAME, "--nocapture"])
        .env("PATH", &bin)
        .env(CHILD_HOME, home.0.path())
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    assert_eq!(fs::metadata(&root)?.ino(), inode);
    verify_tree(&root)?;
    Ok(())
}

#[test]
fn invalid_staging_leaves_the_previous_tree_untouched() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    fs::create_dir(&root)?;
    fs::write(root.join("runner.mjs"), b"// earlier runner\n")?;
    let result = stage_and_promote(&root, &previous, Path::new("/fixture/node"), |staging| {
        stage_package(staging)?;
        fs::write(staging.join(PROXY_PATCHES[0].0), b"wrong proxy")?;
        Ok(())
    });

    let failure = result.unwrap_err().to_string();
    assert!(
        failure.contains("does not match the pinned upstream source"),
        "{failure}"
    );
    assert_eq!(fs::read(root.join("runner.mjs"))?, b"// earlier runner\n");
    assert!(!previous.exists());
    assert_eq!(fs::read_dir(home.0.path())?.count(), 1);
    Ok(())
}

#[test]
fn failed_publish_restores_the_previous_tree() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    fs::create_dir(&root)?;
    fs::write(root.join("runner.mjs"), b"// earlier runner\n")?;
    let missing_staging = home.0.path().join("missing-staging");

    let failure = promote(&missing_staging, &root, &previous).unwrap_err();

    assert!(failure.to_string().contains("publish the staged"));
    assert_eq!(fs::read(root.join("runner.mjs"))?, b"// earlier runner\n");
    assert!(!previous.exists());
    Ok(())
}

#[test]
fn rollback_preserves_a_newly_occupied_destination_and_the_backup() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    fs::create_dir(&root)?;
    fs::create_dir(&previous)?;
    fs::write(previous.join("runner.mjs"), b"// earlier runner\n")?;
    let destination_inode = fs::metadata(&root)?.ino();

    restore_previous(&previous, &root)?;

    assert_eq!(fs::metadata(root)?.ino(), destination_inode);
    assert_eq!(
        fs::read(previous.join("runner.mjs"))?,
        b"// earlier runner\n"
    );
    Ok(())
}

/// npm may be a shell launcher that finds its Node.js through `PATH`.
#[test]
fn npm_runs_in_staging_with_the_operators_environment() -> Result<()> {
    let staging = tempfile::tempdir()?;
    let npm = staging.path().join("npm");
    fs::write(
        &npm,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" \"$PATH\" \"$NODE_OPTIONS\" \"$npm_config_registry\" > npm-ran\n",
    )?;
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755))?;
    let environment = [
        ("PATH", "/usr/bin:/bin"),
        ("NODE_OPTIONS", "--use-system-ca"),
        ("npm_config_registry", "https://registry.example.test/"),
    ]
    .map(|(name, value)| (name.into(), value.into()))
    .into();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_npm(staging.path(), &npm, environment))?;

    assert_eq!(
        fs::read_to_string(staging.path().join("npm-ran"))?,
        "ci --ignore-scripts --no-audit --no-fund --omit=dev\n/usr/bin:/bin\n--use-system-ca\n\
         https://registry.example.test/\n"
    );
    Ok(())
}
