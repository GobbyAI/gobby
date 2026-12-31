//! Operator entry point for acquiring a fresh or damaged SRT installation.

use anyhow::Result;
use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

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

mod trust {
    use super::*;
    use std::os::unix::fs::symlink;

    const NODE_PROBE: &str = r#"#!/bin/sh
[ "$#" -eq 1 ] && [ "$1" = --version ] || exit 64
: > "${0%/*}/node-probed"
[ -z "${NODE_OPTIONS+x}${NODE_PATH+x}${npm_config_userconfig+x}" ] || exit 65
printf 'v21.0.0\n'
"#;

    fn fixture_home() -> Result<tempfile::TempDir> {
        // Keep lookup ancestors outside the shared sticky temporary directory.
        Ok(tempfile::tempdir_in(std::env::current_dir()?)?)
    }

    fn setup_node(home: &Path, mode: u32) -> Result<()> {
        let bin = home.join("bin");
        fs::create_dir(&bin)?;
        let node = bin.join("node");
        fs::write(&node, NODE_PROBE)?;
        fs::set_permissions(&node, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    fn setup_linked_npm(home: &Path) -> Result<PathBuf> {
        let package = home.join("lib/node_modules/npm");
        fs::create_dir_all(package.join("bin"))?;
        fs::create_dir(package.join("lib"))?;
        fs::write(package.join("package.json"), r#"{"name":"npm"}"#)?;
        fs::write(
            package.join("bin/npm-cli.js"),
            "#!/usr/bin/env node\nrequire('../lib/cli.js')\n",
        )?;
        let module = package.join("lib/cli.js");
        fs::write(&module, "'use strict';\n")?;
        symlink(
            "../lib/node_modules/npm/bin/npm-cli.js",
            home.join("bin/npm"),
        )?;
        Ok(module)
    }

    fn assert_unprobed_refusal(home: &Path, reason: &str) -> Result<()> {
        let output = install_command(home).output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            !home.join("bin/node-probed").exists(),
            "installer probed Node before denying the toolchain: {stderr}"
        );
        assert!(stderr.contains(reason), "expected {reason}, got {stderr}");
        assert!(!runtime_root(home).exists());
        Ok(())
    }

    #[test]
    fn refuses_other_account_writable_node_before_invocation() -> Result<()> {
        let home = fixture_home()?;
        setup_node(home.path(), 0o722)?;
        setup_linked_npm(home.path())?;
        assert_unprobed_refusal(home.path(), "managed SRT Node.js executable is not trusted")
    }

    #[test]
    fn refuses_npm_shell_launcher_before_node_invocation() -> Result<()> {
        let home = fixture_home()?;
        setup_node(home.path(), 0o700)?;
        let npm = home.path().join("bin/npm");
        fs::write(&npm, "#!/bin/sh\nexit 64\n")?;
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o700))?;
        assert_unprobed_refusal(home.path(), "managed SRT npm entry point is not trusted")
    }

    #[test]
    fn refuses_writable_bundled_npm_module_before_node_invocation() -> Result<()> {
        let home = fixture_home()?;
        setup_node(home.path(), 0o700)?;
        let module = setup_linked_npm(home.path())?;
        fs::set_permissions(module, fs::Permissions::from_mode(0o622))?;
        assert_unprobed_refusal(home.path(), "managed SRT npm distribution is not trusted")
    }

    #[test]
    fn refuses_writable_ancestor_lookup_root_before_node_invocation() -> Result<()> {
        let home = fixture_home()?;
        setup_node(home.path(), 0o700)?;
        setup_linked_npm(home.path())?;
        let lookup_root = home.path().join("node_modules");
        fs::create_dir(&lookup_root)?;
        fs::set_permissions(lookup_root, fs::Permissions::from_mode(0o722))?;
        assert_unprobed_refusal(home.path(), "managed SRT npm distribution is not trusted")
    }

    #[test]
    fn admits_trusted_linked_npm_and_probes_node_with_scrubbed_environment() -> Result<()> {
        let home = fixture_home()?;
        setup_node(home.path(), 0o700)?;
        setup_linked_npm(home.path())?;

        let output = install_command(home.path())
            .env("NODE_OPTIONS", "--no-warnings")
            .env("NODE_PATH", home.path().join("unused-node-modules"))
            .env("npm_config_userconfig", home.path().join("unused-npmrc"))
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(home.path().join("bin/node-probed").is_file());
        assert!(
            stderr.contains("Node.js 22.12.0 or newer is required"),
            "expected the deliberate version check failure, got {stderr}"
        );
        assert!(!runtime_root(home.path()).exists());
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
        setup_node(home.path(), 0o700)?;
        setup_linked_npm(home.path())?;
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
        setup_node(home.path(), 0o700)?;
        setup_linked_npm(home.path())?;
        let parent = setup_install_parent(home.path())?;
        // The replacement is read-only, so an installer that accepts it fails before any download.
        fs::write(
            home.path().join("bin/node"),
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
        setup_node(home.path(), 0o700)?;
        setup_linked_npm(home.path())?;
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
            setup_node(home.path(), 0o700)?;
            setup_linked_npm(home.path())?;
            fs::write(
                home.path().join("bin/node"),
                format!(
                    "#!/bin/sh\n/bin/sleep 60 </dev/null >/dev/null 2>&1 &\n\
                     printf '%s' \"$!\" > \"${{0%/*}}/descendant.pid\"\n\
                     printf 'v21.0.0\\n'\nexit {exit_code}\n"
                ),
            )?;

            let output = install_command(home.path()).output()?;

            assert_eq!(output.status.code(), Some(1));
            let pid: i32 = fs::read_to_string(home.path().join("bin/descendant.pid"))?.parse()?;
            let deadline = Instant::now() + Duration::from_secs(5);
            // SAFETY: signal 0 only checks whether the process exists.
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(
                    Instant::now() < deadline,
                    "descendant {pid} outlived a probe that exited {exit_code}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    }
}
