use super::*;
use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;

#[test]
fn srt_content_pins_match_python_and_bundled_runner() {
    let source = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../src/gobby/utils/dependency_requirements.py"
    ));
    for (name, digest) in [
        ("tarball_sha256", SRT_RELEASE.tarball_sha256),
        ("lockfile_sha256", SRT_RELEASE.lockfile_sha256),
        ("runner_sha256", SRT_RELEASE.runner_sha256),
        ("http_proxy_sha256", SRT_RELEASE.http_proxy_sha256),
        ("mux_proxy_sha256", SRT_RELEASE.mux_proxy_sha256),
        ("macos_profile_sha256", SRT_RELEASE.macos_profile_sha256),
        ("which_sha256", SRT_RELEASE.which_sha256),
    ] {
        assert!(
            source.contains(&format!("{name}=\"{digest}\"")),
            "{name} differs from Python SRT pin"
        );
    }
    assert_eq!(sha256_hex(BUNDLED_RUNNER), SRT_RELEASE.runner_sha256);
}

/// For a probe that ends by itself: only a hang reaches this, however loaded the host is.
const HANG_GUARD: Duration = Duration::from_secs(60);

#[test]
fn srt_verification_refuses_a_held_install_lock_within_a_bound() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = install_root(home.path());
    let (held_tx, held_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let owner = std::thread::spawn(move || {
        with_install_lock(&root, || {
            held_tx.send(()).unwrap();
            release_rx.recv_timeout(HANG_GUARD).unwrap();
            Ok(())
        })
    });
    held_rx.recv_timeout(HANG_GUARD)?;

    let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
    let probe_path = home.path().to_owned();
    let probe = std::thread::spawn(move || {
        result_tx
            .send(verify_srt_installation(&probe_path))
            .unwrap();
    });
    let result = result_rx.recv_timeout(Duration::from_secs(2));
    release_tx.send(())?;
    owner.join().unwrap()?;
    probe.join().unwrap();
    assert!(
        result
            .context("verification waited on the held install lock")?
            .is_err()
    );
    Ok(())
}

#[test]
fn srt_verification_serializes_two_lock_holders_within_the_bound() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = install_root(home.path());
    let (held_tx, held_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let (start_tx, start_rx) = std::sync::mpsc::sync_channel(1);
    let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
    let first_root = root.clone();
    let first = std::thread::spawn(move || {
        with_install_lock(&first_root, || {
            held_tx.send(()).unwrap();
            release_rx.recv_timeout(HANG_GUARD).unwrap();
            Ok(())
        })
    });
    held_rx.recv_timeout(HANG_GUARD)?;
    let second = std::thread::spawn(move || {
        start_tx.send(()).unwrap();
        result_tx.send(with_install_lock(&root, || Ok(()))).unwrap();
    });
    start_rx.recv_timeout(HANG_GUARD)?;
    let early = result_rx.recv_timeout(Duration::from_millis(100));
    release_tx.send(())?;
    first.join().unwrap()?;
    second.join().unwrap();
    assert!(
        matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
        "verification should wait briefly for the first verifier"
    );
    result_rx.recv_timeout(HANG_GUARD)??;
    Ok(())
}

fn node_script(dir: &Path, body: &str) -> Result<PathBuf> {
    let path = dir.join("node");
    fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

#[test]
fn hung_node_probe_is_killed_at_the_deadline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // `exec` makes sleep the probe process itself, so the kill reaches the hang.
    let node = node_script(dir.path(), "exec sleep 30")?;
    let started = Instant::now();
    let error = check_node_version(&node, Duration::from_millis(200))
        .err()
        .context("a hung probe must be refused")?;
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the probe ran past its deadline"
    );
    Ok(())
}

#[test]
fn inherited_stdout_cannot_outlive_the_node_probe_deadline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let pidfile = dir.path().join("descendant.pid");
    let node = node_script(
        dir.path(),
        &format!(
            "(sleep 30) &\necho $! > '{}'\necho v22.12.0\nexit 0",
            pidfile.display()
        ),
    )?;
    // The deadline clock starts inside `check_node_version`, so the pidfile cannot be awaited
    // first. The 5s budget leaves a loaded shell time to reach `echo $!`; stdout that outlives
    // the deadline would run for 30s.
    let started = Instant::now();
    let result = check_node_version(&node, Duration::from_secs(5));
    let elapsed = started.elapsed();
    let pid: i32 = fs::read_to_string(pidfile)?.trim().parse()?;
    // SAFETY: this is the isolated sleeper created by our fake node, never a user process.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(
        elapsed < Duration::from_secs(15),
        "stdout outlived the deadline: {elapsed:?}"
    );
    let error = result.err().context("inherited stdout must time out")?;
    assert!(error.to_string().contains("timed out"), "{error}");
    Ok(())
}

#[test]
fn nonzero_node_probe_is_refused_even_when_a_version_prints() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let node = node_script(dir.path(), "echo v22.12.0\nexit 1")?;
    let error = check_node_version(&node, HANG_GUARD)
        .err()
        .context("a failing probe must be refused")?;
    assert!(
        error.to_string().contains("could not be verified"),
        "{error}"
    );
    Ok(())
}

#[test]
fn node_version_probe_does_not_inherit_the_parent_environment() -> Result<()> {
    assert!(
        ["CARGO_MANIFEST_DIR", "NEXTEST", "GOBBY_TEST_PROTECT"]
            .into_iter()
            .any(|name| std::env::var_os(name).is_some()),
        "the test runner must supply an inherited-environment witness"
    );
    let dir = tempfile::tempdir()?;
    let node = node_script(
        dir.path(),
        concat!(
            "[ \"$1\" = --version ] || exit 1\n",
            "if [ -n \"${CARGO_MANIFEST_DIR+x}${NEXTEST+x}${GOBBY_TEST_PROTECT+x}\" ]; then\n",
            "    : > \"$0.inherited\"\n",
            "    exit 1\n",
            "fi\n",
            "echo v22.12.0\n",
        ),
    )?;
    let result = check_node_version(&node, HANG_GUARD);
    assert!(
        !node.with_extension("inherited").exists(),
        "Node --version inherited a test runner marker"
    );
    result?;
    Ok(())
}

#[test]
fn node_version_probe_preserves_home_and_path_for_shims() -> Result<()> {
    const FIXTURE_ROOT: &str = "GOBBY_TEST_NODE_VERSION_SHIM_ROOT";
    if let Some(root) = std::env::var_os(FIXTURE_ROOT) {
        let root = PathBuf::from(root);
        let node = node_script(
            &root,
            concat!(
                "[ \"$1\" = --version ] || exit 1\n",
                "[ \"${HOME-}\" = /fixture-home ] || exit 1\n",
                "[ \"${PATH-}\" = /fixture-bin ] || exit 1\n",
                "[ -z \"${NODE_OPTIONS+x}\" ] || exit 1\n",
                "echo v22.12.0\n",
            ),
        )?;
        check_node_version(&node, HANG_GUARD)?;
        fs::write(root.join("shim-verified"), "")?;
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let result = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "nodes::agents::sandbox::verify::tests::node_version_probe_preserves_home_and_path_for_shims",
        ])
        .env(FIXTURE_ROOT, root.path())
        .env("HOME", "/fixture-home")
        .env("PATH", "/fixture-bin")
        .env("NODE_OPTIONS", "fixture-node-options")
        .output()?;
    assert!(result.status.success(), "shim verification failed");
    assert!(root.path().join("shim-verified").try_exists()?);
    Ok(())
}

#[test]
fn current_node_version_passes_and_old_version_is_refused() -> Result<()> {
    let current_dir = tempfile::tempdir()?;
    let current = node_script(current_dir.path(), "echo v22.12.0")?;
    check_node_version(&current, HANG_GUARD)?;
    let old_dir = tempfile::tempdir()?;
    let old = node_script(old_dir.path(), "echo v18.0.0")?;
    let error = check_node_version(&old, HANG_GUARD)
        .err()
        .context("an old node must be refused")?;
    assert!(
        error.to_string().contains("or newer is required"),
        "{error}"
    );
    Ok(())
}
