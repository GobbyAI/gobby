use flate2::read::GzDecoder;
use gobby_core::child::Captured;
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
        if let Some(Ok(held)) = self.0.path().parent().map(held_directory::open) {
            let _ = remove_tree(&held, self.0.path());
        }
    }
}

fn stage_package(staging: &Staging) -> Result<()> {
    let staging = &staging.path;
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
    let held = held_directory::open(home.0.path())?;
    stage_and_promote(&held, &root, &previous, node, stage_package)?;
    verify_tree(&root)?;
    let package = root
        .join("node_modules")
        .join(SRT_RELEASE.package)
        .join("package.json");
    fs::set_permissions(&package, fs::Permissions::from_mode(0o600))?;
    fs::write(package, b"{}")?;

    stage_and_promote(&held, &root, &previous, node, stage_package)?;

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
    let held = held_directory::open(root.parent().context("install root has no parent")?)?;
    let fixture = Path::new("/fixture/node");
    stage_and_promote(&held, &root, &previous, fixture, stage_package)?;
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
    let held = held_directory::open(home.0.path())?;
    let node = Path::new("/fixture/node");
    let result = stage_and_promote(&held, &root, &previous, node, |staging| {
        stage_package(staging)?;
        fs::write(staging.path.join(PROXY_PATCHES[0].0), b"wrong proxy")?;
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
    let held = held_directory::open(home.0.path())?;
    let staging = Staging::create(&held, home.0.path())?;
    fs::remove_dir(&staging.path)?;

    let failure = promote(&held, &staging, &root, &previous).unwrap_err();

    assert!(failure.to_string().contains("publish the staged"));
    assert_eq!(fs::read(root.join("runner.mjs"))?, b"// earlier runner\n");
    assert!(!previous.exists());
    Ok(())
}

#[test]
fn interrupted_promotion_restores_the_verified_previous_tree() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join(SRT_RELEASE.version);
    let previous = root.with_file_name(format!(".{}.previous", SRT_RELEASE.version));
    let held = held_directory::open(home.0.path())?;
    let node = Path::new("/fixture/node");
    stage_and_promote(&held, &root, &previous, node, stage_package)?;
    rename_install(&held, &root, &previous)?;

    let failure = install_locked(&held, &root, OsStr::new("")).unwrap_err();

    assert!(
        failure.to_string().contains("Node.js is required"),
        "{failure:#}"
    );
    assert!(
        root.is_dir(),
        "the verified tree moved aside by the interrupted promotion was not restored"
    );
    verify_tree(&root)?;
    assert!(!previous.exists());
    Ok(())
}

#[test]
fn interrupted_promotion_never_publishes_an_unverifiable_previous_tree() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join(SRT_RELEASE.version);
    let previous = root.with_file_name(format!(".{}.previous", SRT_RELEASE.version));
    fs::create_dir(&previous)?;
    fs::write(previous.join("runner.mjs"), b"// unverifiable runner\n")?;

    let held = held_directory::open(home.0.path())?;
    assert!(install_locked(&held, &root, OsStr::new("")).is_err());

    assert!(!root.exists(), "published an unverifiable previous tree");
    Ok(())
}

#[test]
fn unconfirmed_npm_cleanup_keeps_the_staging_tree() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    let mut used = None;
    let held = held_directory::open(home.0.path())?;
    let node = Path::new("/fixture/node");

    let result = stage_and_promote(&held, &root, &previous, node, |staging| {
        used = Some(staging.path.clone());
        require_npm_success(RunOutcome::TimedOut {
            capture: Captured::default(),
            cleanup: Cleanup::Unconfirmed,
        })
    });

    assert!(result.is_err());
    assert!(!root.exists());
    assert!(
        used.context("acquisition did not run")?.is_dir(),
        "staging was deleted while an npm process could still use it"
    );
    Ok(())
}

#[test]
fn replaced_install_parent_is_refused_before_publication() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let parent = home.0.path().join("srt");
    let moved = home.0.path().join("moved");
    fs::create_dir(&parent)?;
    let root = parent.join("install");
    let previous = parent.join(".previous");
    let held = held_directory::open(&parent)?;
    let node = Path::new("/fixture/node");

    let result = stage_and_promote(&held, &root, &previous, node, |staging| {
        fs::rename(&parent, &moved)?;
        fs::create_dir_all(&staging.path)?;
        stage_package_inputs(&held_directory::open(&staging.path)?)?;
        stage_package(staging)
    });

    assert!(
        !root.exists(),
        "published into a directory that replaced the install parent"
    );
    let failure = format!("{:#}", result.unwrap_err());
    assert!(
        failure.contains("managed SRT install directory changed"),
        "{failure}"
    );
    Ok(())
}

#[test]
fn replaced_install_parent_is_refused_before_staging() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let parent = home.0.path().join("srt");
    let moved = home.0.path().join("moved");
    fs::create_dir(&parent)?;
    let root = parent.join("install");
    let previous = parent.join(".previous");
    let held = held_directory::open(&parent)?;
    fs::rename(&parent, &moved)?;
    fs::create_dir(&parent)?;
    let node = Path::new("/fixture/node");
    let mut written = None;

    let result = stage_and_promote(&held, &root, &previous, node, |_| {
        written = Some(fs::read_dir(&parent)?.count() + fs::read_dir(&moved)?.count());
        bail!("fixture acquisition ran")
    });

    assert!(result.is_err());
    assert_eq!(
        written, None,
        "staging was written and acquisition started after the install parent was replaced"
    );
    assert_eq!(fs::read_dir(&parent)?.count(), 0);
    assert_eq!(fs::read_dir(&moved)?.count(), 0);
    Ok(())
}

#[test]
fn staging_stays_in_the_held_directory_after_its_name_is_taken() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let parent = home.0.path().join("srt");
    let moved = home.0.path().join("moved");
    fs::create_dir(&parent)?;
    let held = held_directory::open(&parent)?;
    fs::rename(&parent, &moved)?;
    fs::create_dir(&parent)?;

    let staging = Staging::create(&held, &parent)?;
    stage_package_inputs(&staging.directory)?;

    let name = staging.path.file_name().context("staging has no name")?;
    assert_eq!(
        fs::read(moved.join(name).join("package-lock.json"))?,
        LOCKFILE
    );
    assert_eq!(fs::read_dir(&parent)?.count(), 0);
    Ok(())
}

#[test]
fn publication_stays_in_the_held_directory_after_its_name_is_taken() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let parent = home.0.path().join("srt");
    let moved = home.0.path().join("moved");
    let root = parent.join("install");
    fs::create_dir(&parent)?;
    let held = held_directory::open(&parent)?;
    let staging = Staging::create(&held, &parent)?;
    fs::rename(&parent, &moved)?;
    fs::create_dir_all(&staging.path)?;
    let foreign = parent.join(".previous");
    fs::create_dir(&foreign)?;
    fs::write(foreign.join("sentinel"), b"foreign\n")?;

    promote(&held, &staging, &root, &foreign)?;

    assert!(moved.join("install").is_dir());
    assert!(!root.exists(), "published into the replacement directory");
    assert!(
        foreign.join("sentinel").is_file(),
        "removed .previous from the replacement directory"
    );
    Ok(())
}

#[test]
fn failed_publication_restores_the_held_backup_after_its_name_is_taken() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let parent = home.0.path().join("srt");
    let moved = home.0.path().join("moved");
    let root = parent.join("install");
    fs::create_dir_all(&root)?;
    fs::write(root.join("runner.mjs"), b"// earlier runner\n")?;
    let held = held_directory::open(&parent)?;
    let staging = Staging::create(&held, &parent)?;
    fs::remove_dir(&staging.path)?;
    fs::rename(&parent, &moved)?;
    fs::create_dir_all(&root)?;

    let result = promote(&held, &staging, &root, &parent.join(".previous"));

    assert!(result.is_err());
    assert!(
        moved.join("install/runner.mjs").is_file(),
        "the replacement directory suppressed the rollback"
    );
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

    let held = held_directory::open(home.0.path())?;
    restore_previous(&held, &previous, &root)?;

    assert_eq!(fs::metadata(root)?.ino(), destination_inode);
    assert_eq!(
        fs::read(previous.join("runner.mjs"))?,
        b"// earlier runner\n"
    );
    Ok(())
}

/// Move the staging directory aside and fill a new one under its name in the same parent.
fn swap_staging(staging: &Staging) -> Result<()> {
    fs::rename(&staging.path, staging.path.with_file_name("moved-staging"))?;
    fs::create_dir(&staging.path)?;
    stage_package_inputs(&held_directory::open(&staging.path)?)?;
    stage_package(staging)
}

#[test]
fn replaced_staging_directory_is_never_published() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    fs::create_dir(&root)?;
    fs::write(root.join("runner.mjs"), b"// earlier runner\n")?;
    let held = held_directory::open(home.0.path())?;
    let node = Path::new("/fixture/node");

    let result = stage_and_promote(&held, &root, &previous, node, swap_staging);

    assert_eq!(
        fs::read(root.join("runner.mjs"))?,
        b"// earlier runner\n",
        "published a directory that replaced the staging directory"
    );
    let failure = format!("{:#}", result.unwrap_err());
    assert!(
        failure.contains("managed SRT staging directory changed"),
        "{failure}"
    );
    assert!(!previous.exists());
    Ok(())
}

#[test]
fn cleanup_keeps_a_directory_that_replaced_staging() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let previous = home.0.path().join(".previous");
    let held = held_directory::open(home.0.path())?;
    let node = Path::new("/fixture/node");
    let mut replacement = None;

    let result = stage_and_promote(&held, &root, &previous, node, |staging| {
        swap_staging(staging)?;
        replacement = Some(staging.path.clone());
        bail!("fixture acquisition failed")
    });

    assert!(result.is_err());
    assert!(!root.exists());
    assert!(
        replacement
            .context("acquisition did not run")?
            .join("package.json")
            .is_file(),
        "cleanup removed a directory that replaced the staging directory"
    );
    Ok(())
}

#[test]
fn directory_swapped_in_during_publication_is_withdrawn() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let root = home.0.path().join("install");
    let held = held_directory::open(home.0.path())?;
    let staging = Staging::create(&held, home.0.path())?;
    fs::rename(&staging.path, home.0.path().join("moved-staging"))?;
    fs::create_dir(&root)?;
    fs::write(root.join("sentinel"), b"foreign\n")?;

    let failure = confirm_published(&held, &staging, &root).unwrap_err();

    assert!(
        failure.to_string().contains("staging directory changed"),
        "{failure:#}"
    );
    assert!(!root.exists(), "an unverified tree stayed published");
    assert!(staging.path.join("sentinel").is_file());
    Ok(())
}

/// npm may be a shell launcher that finds its Node.js through `PATH`.
#[test]
fn npm_runs_in_staging_with_the_operators_environment() -> Result<()> {
    let home = Home(tempfile::tempdir()?);
    let held = held_directory::open(home.0.path())?;
    let staging = Staging::create(&held, home.0.path())?;
    let npm = staging.path.join("npm");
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
        .block_on(run_npm(&staging, &npm, environment))?;

    assert_eq!(
        fs::read_to_string(staging.path.join("npm-ran"))?,
        "ci --ignore-scripts --no-audit --no-fund --omit=dev\n/usr/bin:/bin\n--use-system-ca\n\
         https://registry.example.test/\n"
    );
    Ok(())
}
