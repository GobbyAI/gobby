//! Operator entry point for acquiring a fresh or damaged SRT installation.

use anyhow::{Context, Result};
use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

fn runtime_root(home: &Path) -> PathBuf {
    home.join("tools/srt").join(SRT_VERSION)
}

fn install_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gdaemon"));
    command
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("PATH", home.join("bin"))
        .arg("srt-install");
    command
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

    let output = install_command(home).output()?;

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

mod toolchain {
    use super::*;
    use std::os::unix::fs::symlink;

    // The unsupported version stops every row before npm or a download can start.
    const NODE_PROBE: &str = r#"#!/bin/sh
[ "$#" -eq 1 ] && [ "$1" = --version ] || exit 64
printf '%s %s' "${NODE_OPTIONS-}" "${npm_config_userconfig-}" > "${0%/*}/node-probed"
printf 'v21.0.0\n'
"#;
    const NODE: &str = "Cellar/node/21.0.0/bin/node";
    const NODE_PROBED: &str = "Cellar/node/21.0.0/bin/node-probed";
    const NPM_PACKAGE: &str = "lib/node_modules/npm";

    fn fixture_home() -> Result<tempfile::TempDir> {
        // Keep the fixture outside the shared sticky temporary directory.
        Ok(tempfile::tempdir_in(std::env::current_dir()?)?)
    }

    fn set_mode(path: &Path, mode: u32) -> Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    /// Homebrew's layout: `bin` links node into `Cellar` and npm into `lib/node_modules`.
    fn setup_toolchain(home: &Path) -> Result<()> {
        for directory in [
            "bin",
            "lib",
            "lib/node_modules",
            "lib/node_modules/npm",
            "lib/node_modules/npm/bin",
            "Cellar",
            "Cellar/node",
            "Cellar/node/21.0.0",
            "Cellar/node/21.0.0/bin",
        ] {
            let directory = home.join(directory);
            fs::create_dir(&directory)?;
            set_mode(&directory, 0o755)?;
        }
        let node = home.join(NODE);
        fs::write(&node, NODE_PROBE)?;
        set_mode(&node, 0o755)?;
        let package = home.join(NPM_PACKAGE);
        fs::write(package.join("package.json"), r#"{"name":"npm"}"#)?;
        let entry = package.join("bin/npm-cli.js");
        fs::write(&entry, "#!/usr/bin/env node\nprocess.exit(64)\n")?;
        set_mode(&entry, 0o755)?;
        symlink("../Cellar/node/21.0.0/bin/node", home.join("bin/node"))?;
        symlink(
            "../lib/node_modules/npm/bin/npm-cli.js",
            home.join("bin/npm"),
        )?;
        Ok(())
    }

    /// The deliberate Node version failure comes after the npm lookup and right before staging.
    fn assert_reaches_acquisition(home: &Path, command: &mut Command) -> Result<String> {
        let output = command.output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("Node.js 22.12.0 or newer is required"),
            "expected the deliberate version check failure, got {stderr}"
        );
        assert!(home.join(NODE_PROBED).is_file(), "{stderr}");
        assert!(!runtime_root(home).exists());
        Ok(stderr)
    }

    fn warns_about(stderr: &str, path: &Path) -> bool {
        let path = path.display().to_string();
        stderr
            .lines()
            .any(|line| line.starts_with("Warning: ") && line.contains(&path))
    }

    #[test]
    fn group_writable_homebrew_layout_reaches_acquisition() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        for directory in ["bin", "lib", "Cellar"] {
            set_mode(&home.path().join(directory), 0o775)?;
        }

        assert_reaches_acquisition(home.path(), &mut install_command(home.path()))?;
        Ok(())
    }

    #[test]
    fn npm_link_outside_its_package_root_reaches_acquisition() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let shared = home.path().join("shared-module");
        fs::create_dir(&shared)?;
        symlink(&shared, home.path().join(NPM_PACKAGE).join("shared"))?;

        assert_reaches_acquisition(home.path(), &mut install_command(home.path()))?;
        Ok(())
    }

    #[test]
    fn world_writable_tool_directory_warns_and_reaches_acquisition() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let bin = home.path().join("bin");
        set_mode(&bin, 0o777)?;

        let stderr = assert_reaches_acquisition(home.path(), &mut install_command(home.path()))?;

        assert!(warns_about(&stderr, &bin), "{stderr}");
        Ok(())
    }

    #[test]
    fn world_writable_npm_package_root_warns_and_reaches_acquisition() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let package = home.path().join(NPM_PACKAGE);
        set_mode(&package, 0o777)?;

        let stderr = assert_reaches_acquisition(home.path(), &mut install_command(home.path()))?;

        assert!(warns_about(&stderr, &package), "{stderr}");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tool_directory_writable_through_an_acl_warns_and_reaches_acquisition() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let bin = home.path().join("bin");
        let status = Command::new("/bin/chmod")
            .args(["+a", "everyone allow add_file,delete_child"])
            .arg(&bin)
            .status()?;
        assert!(status.success());

        let stderr = assert_reaches_acquisition(home.path(), &mut install_command(home.path()))?;

        assert!(warns_about(&stderr, &bin), "{stderr}");
        Ok(())
    }

    #[test]
    fn private_toolchain_gives_no_warning_and_node_gets_the_operators_environment() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;

        let stderr = assert_reaches_acquisition(
            home.path(),
            install_command(home.path())
                .env("NODE_OPTIONS", "--no-warnings")
                .env("npm_config_userconfig", "/unused/npmrc"),
        )?;

        assert!(!warns_about(&stderr, home.path()), "{stderr}");
        assert_eq!(
            fs::read_to_string(home.path().join(NODE_PROBED))?,
            "--no-warnings /unused/npmrc"
        );
        Ok(())
    }

    #[test]
    fn npm_shell_launcher_reaches_acquisition() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let npm = home.path().join("bin/npm");
        fs::remove_file(&npm)?;
        fs::write(&npm, "#!/bin/sh\nexit 64\n")?;
        set_mode(&npm, 0o755)?;

        assert_reaches_acquisition(home.path(), &mut install_command(home.path()))?;
        Ok(())
    }

    /// Put `script` in place of the link to Node, so the installer runs it from `bin`.
    fn replace_node(home: &Path, script: &str) -> Result<()> {
        let node = home.join("bin/node");
        fs::remove_file(&node)?;
        fs::write(&node, script)?;
        set_mode(&node, 0o755)
    }

    fn assert_unprobed_refusal(home: &Path, reason: &str) -> Result<()> {
        let output = install_command(home).output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            !home.join(NODE_PROBED).exists(),
            "installer probed Node before the refusal: {stderr}"
        );
        assert!(stderr.contains(reason), "expected {reason}, got {stderr}");
        assert!(!runtime_root(home).exists());
        Ok(())
    }

    fn setup_install_parent(home: &Path) -> Result<PathBuf> {
        let parent = home.join("tools/srt");
        fs::create_dir_all(&parent)?;
        Ok(parent)
    }

    #[test]
    fn refuses_other_account_writable_install_parent_before_node_invocation() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let parent = setup_install_parent(home.path())?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;

        assert_unprobed_refusal(home.path(), "managed SRT install directory is not trusted")?;

        assert_eq!(
            fs::read_dir(parent)?.count(),
            0,
            "installer wrote into an untrusted directory"
        );
        Ok(())
    }

    #[test]
    fn install_parent_replaced_during_the_node_probe_is_refused() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let parent = setup_install_parent(home.path())?;
        // The replacement is read-only, so an installer that accepts it fails before any download.
        replace_node(
            home.path(),
            "#!/bin/sh\ncd \"${0%/*}/../tools\" || exit 64\n\
             /bin/mv srt moved && /bin/mkdir -m 500 srt || exit 65\n\
             printf 'v22.12.0\\n'\n",
        )?;

        let output = install_command(home.path()).output()?;

        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(home.path().join("tools/moved").is_dir(), "{stderr}");
        assert!(
            stderr.contains("managed SRT install directory changed"),
            "installer accepted a replaced install directory: {stderr}"
        );
        assert_eq!(fs::read_dir(parent)?.count(), 0);
        Ok(())
    }

    #[test]
    fn held_install_lock_is_refused_before_node_invocation() -> Result<()> {
        let home = fixture_home()?;
        setup_toolchain(home.path())?;
        let parent = setup_install_parent(home.path())?;
        let lock = fs::File::create(parent.join(format!(".{SRT_VERSION}.lock")))?;
        lock.try_lock()?;

        assert_unprobed_refusal(
            home.path(),
            "managed SRT install lock could not be acquired",
        )
    }

    #[test]
    fn node_probe_descendants_end_with_the_probe() -> Result<()> {
        for exit_code in [0, 70] {
            let home = fixture_home()?;
            setup_toolchain(home.path())?;
            // The probe and its descendant hold the pipe's write end, so it closes when both end.
            let pipe = home.path().join("bin/descendant.pipe");
            assert!(Command::new("mkfifo").arg(&pipe).status()?.success());
            replace_node(
                home.path(),
                &format!(
                    "#!/bin/sh\nexec 3>\"${{0%/*}}/descendant.pipe\"\n\
                     /bin/sleep 60 </dev/null >/dev/null 2>&1 &\n\
                     printf '%s' \"$!\" >&3\n\
                     printf 'v21.0.0\\n'\nexit {exit_code}\n"
                ),
            )?;
            let (closed, pipe_closed) = mpsc::channel();
            std::thread::spawn(move || closed.send(fs::read_to_string(pipe)));

            let output = install_command(home.path()).output()?;

            assert_eq!(output.status.code(), Some(1));
            let pid = pipe_closed
                .recv_timeout(Duration::from_secs(5))
                .with_context(|| {
                    format!("a descendant outlived a probe that exited {exit_code}")
                })??;
            assert!(!pid.is_empty(), "the probe started no descendant");
        }
        Ok(())
    }
}
