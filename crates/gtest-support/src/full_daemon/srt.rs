//! The managed sandbox runtime (SRT) every run home links to. The start proof restages SRT when
//! the sandbox is on, and a fresh home has no install, so without this the proof would need the
//! installer, which downloads the runtime and runs `npm ci`. The harness never downloads: it
//! seeds one shared home beside the built binaries, as gterm is built there once, by a real copy
//! of the machine's installed runtime (read-only, as the copy source only), verifies the copy
//! with the checkout's own verifier, and links each run home's install root to it. A missing or
//! unverifiable installed runtime fails setup and names `gobby install srt` as the fix.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{FullDaemonError, daemon_environment, prefix_path};

/// Links the run home to the shared install. A host with no `node` on the test's PATH stages
/// nothing: the verifier needs node, and the proof refuses there with or without an install.
/// The installed Gobby home comes from the test process's own environment (a builder lookup
/// carries only the hub variables) and is read only as the copy source.
pub fn stage_srt(
    gdaemon: &Path,
    repo_root: &Path,
    python: &Path,
    home: &Path,
) -> Result<(), FullDaemonError> {
    let Some(node) = node_dir() else {
        return Ok(());
    };
    let installed = installed_home().ok_or_else(|| {
        FullDaemonError::Missing(
            "no installed Gobby home to copy the SRT runtime from: neither GOBBY_HOME nor HOME \
             is set"
                .into(),
        )
    })?;
    link_srt(
        &ensure_srt(gdaemon, repo_root, python, &node, &installed)?,
        home,
    )
}

/// The machine's installed Gobby home, as the installer resolves it: a nonblank `GOBBY_HOME`,
/// else `HOME/.gobby`.
fn installed_home() -> Option<PathBuf> {
    match std::env::var("GOBBY_HOME") {
        Ok(home) if !home.trim().is_empty() => Some(PathBuf::from(home)),
        _ => std::env::var("HOME")
            .ok()
            .filter(|home| !home.trim().is_empty())
            .map(|home| PathBuf::from(home).join(".gobby")),
    }
}

/// The directory holding the host's `node`, found on the test's own PATH.
fn node_dir() -> Option<PathBuf> {
    let output = Command::new("/usr/bin/which").arg("node").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let found = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    found.parent().map(Path::to_path_buf)
}

/// Seeds the shared home `<target>/gobby-test-srt-home` from the installed runtime and returns
/// its install root. The checkout's own pin names the version and the checkout's own verifier
/// accepts the copy, with the host's node first on its PATH and `GOBBY_HOME` set to the shared
/// home only, so the installed home is read solely as the copy source.
fn ensure_srt(
    gdaemon: &Path,
    repo_root: &Path,
    python: &Path,
    node: &Path,
    installed: &Path,
) -> Result<PathBuf, FullDaemonError> {
    let target = gdaemon.parent().and_then(Path::parent).ok_or_else(|| {
        FullDaemonError::Missing(format!("no target directory above {}", gdaemon.display()))
    })?;
    let shared = target.join("gobby-test-srt-home");
    fs::create_dir_all(&shared)
        .map_err(|error| FullDaemonError::Io(format!("create the shared SRT home: {error}")))?;
    let mut environment = daemon_environment(repo_root, python, &shared);
    prefix_path(&mut environment, node);
    let run = |script: &str| {
        Command::new(python)
            .args(["-c", script])
            .env_clear()
            .envs(environment.iter().cloned())
            .current_dir(&shared)
            .output()
    };
    let output = run(
        "from gobby.utils.dependency_requirements import SRT_RELEASE; print(SRT_RELEASE.version)",
    )
    .map_err(|error| FullDaemonError::Io(format!("read the SRT pin: {error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout.lines().last().map(str::trim).unwrap_or_default();
    if !output.status.success() || version.is_empty() {
        return Err(FullDaemonError::Missing(format!(
            "the checkout's SRT pin could not be read:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let relative = Path::new("tools").join("srt").join(version);
    let install = shared.join(&relative);
    // The verifier checks the pinned root under GOBBY_HOME, which is `install`.
    let verify = |_: &Path| -> Result<(), String> {
        let output = run("from gobby.agents.srt_runtime import srt_install_lock, \
             verify_srt_installation_locked\n\
             with srt_install_lock():\n    verify_srt_installation_locked()")
        .map_err(|error| format!("run the SRT verifier: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("the SRT verifier failed")
            .trim()
            .to_owned())
    };
    seed_srt(&installed.join(&relative), &install, &verify)?;
    Ok(install)
}

/// Makes `install` (the pinned runtime's root inside the target's shared home) a verified real
/// copy of `source` (the installed runtime's root for the same version) and never downloads.
/// An `install` that `verify` accepts is kept as it is. Otherwise `source` is copied into a
/// fresh staging directory beside `install` named `.<version>.seed-<suffix>` (files with their
/// bytes and modes, symlinks as symlinks with the same target, no write bit left anywhere),
/// stale staging directories of that name and an unverifiable `install` are removed, the copy
/// is renamed to `install`, and `verify` runs on it. A missing `source` or a copy `verify`
/// refuses fails with a message naming `source` and `gobby install srt`; a refused copy is
/// removed.
/// The whole step holds an exclusive lock on `.<version>.seed.lock` beside `install`, so
/// concurrent test processes seed at most once and never remove each other's staging. Every
/// removal is of `install` or a staging sibling, inside `install`'s parent.
#[cfg(unix)]
fn seed_srt(
    source: &Path,
    install: &Path,
    verify: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(), FullDaemonError> {
    use nix::fcntl::{Flock, FlockArg};

    let (Some(parent), Some(version)) = (install.parent(), install.file_name()) else {
        return Err(FullDaemonError::Missing(format!(
            "no parent or version in {}",
            install.display()
        )));
    };
    let version = version.to_string_lossy();
    let io = |context: String| {
        move |error: std::io::Error| FullDaemonError::Io(format!("{context}: {error}"))
    };
    fs::create_dir_all(parent).map_err(io(format!("create {}", parent.display())))?;
    let lock_path = parent.join(format!(".{version}.seed.lock"));
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(io(format!("open {}", lock_path.display())))?;
    let _lock = Flock::lock(lock_file, FlockArg::LockExclusive).map_err(|(_, errno)| {
        FullDaemonError::Io(format!("lock {}: {errno}", lock_path.display()))
    })?;

    if verify(install).is_ok() {
        return Ok(());
    }
    let refused = |reason: &str| {
        FullDaemonError::Missing(format!(
            "the installed SRT runtime {} cannot seed the test home ({reason}); run \
             `gobby install srt` from this checkout so the installed runtime matches its pins",
            source.display()
        ))
    };
    if !source.is_dir() {
        return Err(refused("it is missing"));
    }
    let prefix = format!(".{version}.seed-");
    for entry in fs::read_dir(parent).map_err(io(format!("read {}", parent.display())))? {
        let entry = entry.map_err(io(format!("read {}", parent.display())))?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            remove_tree(&entry.path())?;
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let staging = parent.join(format!("{prefix}{}-{nanos}", std::process::id()));
    if let Err(error) = copy_tree(source, &staging) {
        remove_tree(&staging)?;
        return Err(error);
    }
    remove_tree(install)?;
    fs::rename(&staging, install).map_err(io(format!(
        "rename {} to {}",
        staging.display(),
        install.display()
    )))?;
    if let Err(reason) = verify(install) {
        remove_tree(install)?;
        return Err(refused(&reason));
    }
    Ok(())
}

#[cfg(windows)]
fn seed_srt(
    _source: &Path,
    _install: &Path,
    _verify: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(), FullDaemonError> {
    Err(FullDaemonError::Unsupported(
        "seeding the SRT test home needs Unix permissions and links".into(),
    ))
}

/// Copies `source` to the new directory `destination` without following links inside it:
/// files keep their bytes and permission bits less every write bit, links are recreated with
/// the same target, and directories end at 0o555 once their entries are in place.
#[cfg(unix)]
fn copy_tree(source: &Path, destination: &Path) -> Result<(), FullDaemonError> {
    use std::os::unix::fs::PermissionsExt;

    let io = |path: &Path, step: &str| {
        let path = path.display().to_string();
        let step = step.to_owned();
        move |error: std::io::Error| FullDaemonError::Io(format!("{step} {path}: {error}"))
    };
    fs::create_dir(destination).map_err(io(destination, "create"))?;
    for entry in fs::read_dir(source).map_err(io(source, "read"))? {
        let from = entry.map_err(io(source, "read"))?.path();
        let to = destination.join(from.file_name().unwrap_or_default());
        let kind = fs::symlink_metadata(&from)
            .map_err(io(&from, "stat"))?
            .file_type();
        if kind.is_symlink() {
            let target = fs::read_link(&from).map_err(io(&from, "read the link"))?;
            symlink(&target, &to).map_err(io(&to, "link"))?;
        } else if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to).map_err(io(&from, "copy"))?;
            let mode = fs::metadata(&to)
                .map_err(io(&to, "stat"))?
                .permissions()
                .mode();
            fs::set_permissions(&to, fs::Permissions::from_mode(mode & !0o222))
                .map_err(io(&to, "make read-only"))?;
        } else {
            return Err(FullDaemonError::Io(format!(
                "copy {}: not a file, directory or link",
                from.display()
            )));
        }
    }
    fs::set_permissions(destination, fs::Permissions::from_mode(0o555))
        .map_err(io(destination, "make read-only"))
}

/// Removes `path` if present: a link or file is unlinked, a directory tree (read-only, as a
/// seeded install is) gets its owner write bits back without following links, then goes.
#[cfg(unix)]
fn remove_tree(path: &Path) -> Result<(), FullDaemonError> {
    use std::os::unix::fs::PermissionsExt;

    let io = |step: &str| {
        let message = format!("{step} {}", path.display());
        move |error: std::io::Error| FullDaemonError::Io(format!("{message}: {error}"))
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !meta.is_dir() {
        return fs::remove_file(path).map_err(io("remove"));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(io("make writable"))?;
    for entry in fs::read_dir(path).map_err(io("read"))? {
        let child = entry.map_err(io("read"))?.path();
        if fs::symlink_metadata(&child).is_ok_and(|meta| meta.is_dir()) {
            remove_tree(&child)?;
        }
    }
    fs::remove_dir_all(path).map_err(io("remove"))
}

/// Links `<home>/tools/srt/<version>` to the shared install. The version is the shared install
/// root's own directory name, so no pin is repeated here.
fn link_srt(install: &Path, home: &Path) -> Result<(), FullDaemonError> {
    let version = install
        .file_name()
        .ok_or_else(|| FullDaemonError::Missing(format!("no version in {}", install.display())))?;
    let tools = home.join("tools").join("srt");
    fs::create_dir_all(&tools)
        .map_err(|error| FullDaemonError::Io(format!("create the home SRT directory: {error}")))?;
    symlink(install, &tools.join(version))
        .map_err(|error| FullDaemonError::Io(format!("link the shared SRT install: {error}")))
}

#[cfg(unix)]
fn symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(original, link)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn link_srt_points_the_home_install_root_at_the_shared_install() {
        let shared = tempfile::tempdir().expect("tempdir");
        let install = shared.path().join("tools").join("srt").join("9.9.9");
        fs::create_dir_all(&install).expect("create the shared install");
        let home = tempfile::tempdir().expect("tempdir");
        link_srt(&install, home.path()).expect("link the install");
        let root = home.path().join("tools").join("srt").join("9.9.9");
        assert_eq!(
            fs::read_link(&root).expect("the home install root is a link"),
            install,
            "the home's install root, named by the shared install's version, links to it"
        );
    }

    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink as unix_symlink};

    const RECEIPT: &[u8] = b"{\"version\": \"9.9.9\"}\n";
    const RUNNER: &[u8] = b"console.log('srt runner');\n";
    const PACKAGE: &[u8] = b"{\"name\": \"@anthropic-ai/sandbox-runtime\"}\n";
    const HELPER: &[u8] = b"\x7fELF fake seccomp helper";
    const LINK_TARGET: &str = "../@anthropic-ai/sandbox-runtime/package.json";

    /// One entry of a tree snapshot: file bytes and permission bits, a symlink's target, or a
    /// directory.
    #[derive(Debug, PartialEq, Eq)]
    enum Entry {
        Dir,
        File { bytes: Vec<u8>, mode: u32 },
        Link(PathBuf),
    }

    /// Builds a read-only synthetic installed runtime at `<tmp>/installed/tools/srt/9.9.9`.
    fn make_source(tmp: &Path) -> PathBuf {
        let source = tmp
            .join("installed")
            .join("tools")
            .join("srt")
            .join("9.9.9");
        let package_dir = source
            .join("node_modules")
            .join("@anthropic-ai")
            .join("sandbox-runtime");
        let seccomp = package_dir.join("vendor").join("seccomp").join("arm64");
        let bin = source.join("node_modules").join(".bin");
        fs::create_dir_all(&seccomp).expect("create the seccomp directory");
        fs::create_dir_all(&bin).expect("create the .bin directory");
        fs::write(source.join("receipt.json"), RECEIPT).expect("write receipt.json");
        fs::write(source.join("runner.mjs"), RUNNER).expect("write runner.mjs");
        fs::write(package_dir.join("package.json"), PACKAGE).expect("write package.json");
        fs::write(seccomp.join("apply-seccomp"), HELPER).expect("write apply-seccomp");
        unix_symlink(LINK_TARGET, bin.join("srt")).expect("link .bin/srt");
        make_read_only(&source);
        source
    }

    /// Makes a tree read-only like a real install: files 0o444, the seccomp helper 0o555,
    /// directories 0o555. Symlinks are left alone. Children go first so the walk can still
    /// read each directory.
    fn make_read_only(path: &Path) {
        let meta = fs::symlink_metadata(path).expect("stat the source entry");
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            for child in fs::read_dir(path).expect("read the source directory") {
                make_read_only(&child.expect("source directory entry").path());
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o555))
                .expect("make the directory read-only");
        } else {
            let mode = if path.file_name().is_some_and(|name| name == "apply-seccomp") {
                0o555
            } else {
                0o444
            };
            fs::set_permissions(path, fs::Permissions::from_mode(mode))
                .expect("make the file read-only");
        }
    }

    /// Restores owner write bits across a tree (directories u+rwx, files u+rw) without
    /// following symlinks, so the tempdir can be removed when it drops.
    fn restore_writable(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let mode = meta.permissions().mode();
        if meta.is_dir() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
            if let Ok(children) = fs::read_dir(path) {
                for child in children.flatten() {
                    restore_writable(&child.path());
                }
            }
        } else {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o600));
        }
    }

    /// Snapshots a tree relative to `root`, without following symlinks.
    fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
        let mut entries = BTreeMap::new();
        snapshot_into(root, root, &mut entries);
        entries
    }

    fn snapshot_into(root: &Path, path: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
        let meta = fs::symlink_metadata(path).expect("stat a tree entry");
        let relative = path
            .strip_prefix(root)
            .expect("entry under root")
            .to_path_buf();
        if meta.file_type().is_symlink() {
            entries.insert(
                relative,
                Entry::Link(fs::read_link(path).expect("read a link")),
            );
        } else if meta.is_dir() {
            entries.insert(relative, Entry::Dir);
            for child in fs::read_dir(path).expect("read a tree directory") {
                snapshot_into(root, &child.expect("tree entry").path(), entries);
            }
        } else {
            entries.insert(
                relative,
                Entry::File {
                    bytes: fs::read(path).expect("read a tree file"),
                    mode: meta.permissions().mode() & 0o7777,
                },
            );
        }
    }

    /// Every non-symlink entry of a tree with its permission bits, without following symlinks.
    fn modes(root: &Path) -> Vec<(PathBuf, u32)> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(path) = stack.pop() {
            let meta = fs::symlink_metadata(&path).expect("stat a tree entry");
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                for child in fs::read_dir(&path).expect("read a tree directory") {
                    stack.push(child.expect("tree entry").path());
                }
            }
            found.push((path, meta.permissions().mode() & 0o7777));
        }
        found
    }

    /// Names of `.<version>.seed-*` staging siblings left beside `install`.
    fn staging_siblings(install: &Path) -> Vec<String> {
        let version = install
            .file_name()
            .expect("install has a version")
            .to_string_lossy()
            .into_owned();
        let prefix = format!(".{version}.seed-");
        fs::read_dir(install.parent().expect("install has a parent"))
            .expect("read the install's parent")
            .map(|entry| {
                entry
                    .expect("parent entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.starts_with(&prefix))
            .collect()
    }

    /// The install target `<tmp>/target-home/tools/srt/9.9.9`, with its parent created.
    fn install_target(tmp: &Path) -> PathBuf {
        let parent = tmp.join("target-home").join("tools").join("srt");
        fs::create_dir_all(&parent).expect("create the install's parent");
        parent.join("9.9.9")
    }

    #[test]
    fn seed_srt_copies_a_fresh_install_from_the_installed_runtime_and_verifies_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = make_source(tmp.path());
        let install = install_target(tmp.path());
        let before = snapshot(&source);
        let calls = RefCell::new(Vec::<PathBuf>::new());
        let verify = |path: &Path| -> Result<(), String> {
            calls.borrow_mut().push(path.to_path_buf());
            if path.join("receipt.json").exists() {
                Ok(())
            } else {
                Err("no receipt".into())
            }
        };

        let result = seed_srt(&source, &install, &verify);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            result.expect("seeding a fresh install from the installed runtime succeeds");
            let meta = fs::symlink_metadata(&install).expect("the install exists");
            assert!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "the install is a real directory, not a link to the source"
            );
            assert_eq!(
                snapshot(&install),
                before,
                "the install holds the source's files with their bytes and modes and its links"
            );
            assert_eq!(
                fs::read(install.join("receipt.json")).expect("read the copied receipt"),
                RECEIPT
            );
            assert_eq!(
                fs::read(install.join("runner.mjs")).expect("read the copied runner"),
                RUNNER
            );
            let package_dir = install
                .join("node_modules")
                .join("@anthropic-ai")
                .join("sandbox-runtime");
            assert_eq!(
                fs::read(package_dir.join("package.json")).expect("read the copied package"),
                PACKAGE
            );
            let helper = package_dir
                .join("vendor")
                .join("seccomp")
                .join("arm64")
                .join("apply-seccomp");
            assert_eq!(fs::read(&helper).expect("read the copied helper"), HELPER);
            let link = install.join("node_modules").join(".bin").join("srt");
            assert!(
                fs::symlink_metadata(&link)
                    .expect("the copied link exists")
                    .file_type()
                    .is_symlink(),
                "the .bin entry is copied as a symlink"
            );
            assert_eq!(
                fs::read_link(&link).expect("read the copied link"),
                fs::read_link(source.join("node_modules").join(".bin").join("srt"))
                    .expect("read the source link"),
                "the copied link keeps the source's relative target"
            );
            for (path, mode) in modes(&install) {
                assert_eq!(
                    mode & 0o222,
                    0,
                    "no write bit is left on {} (mode {mode:o})",
                    path.display()
                );
            }
            let helper_mode = fs::metadata(&helper)
                .expect("stat the helper")
                .permissions()
                .mode();
            assert_ne!(
                helper_mode & 0o111,
                0,
                "the seccomp helper stays executable"
            );
            assert_eq!(
                calls.borrow().last(),
                Some(&install),
                "verify runs last on the renamed install"
            );
            assert!(
                staging_siblings(&install).is_empty(),
                "no staging directory is left beside the install: {:?}",
                staging_siblings(&install)
            );
            assert_eq!(snapshot(&source), before, "the source is unchanged");
        }));
        restore_writable(tmp.path());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn seed_srt_keeps_an_install_that_verifies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = tmp
            .path()
            .join("installed")
            .join("tools")
            .join("srt")
            .join("9.9.9");
        let install = install_target(tmp.path());
        fs::create_dir_all(&install).expect("create the install");
        fs::write(install.join("marker"), b"kept").expect("write the marker");
        let calls = RefCell::new(Vec::<PathBuf>::new());
        let verify = |path: &Path| -> Result<(), String> {
            calls.borrow_mut().push(path.to_path_buf());
            Ok(())
        };

        seed_srt(&source, &install, &verify)
            .expect("a verified install is kept even with no source");

        assert_eq!(
            fs::read(install.join("marker")).expect("the marker is still there"),
            b"kept"
        );
        assert_eq!(
            *calls.borrow(),
            vec![install.clone()],
            "verify runs exactly once, on the install"
        );
    }

    #[test]
    fn seed_srt_fails_clearly_without_a_source_and_creates_no_install() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = tmp
            .path()
            .join("installed")
            .join("tools")
            .join("srt")
            .join("9.9.9");
        let install = install_target(tmp.path());
        let verify = |_: &Path| -> Result<(), String> { Err("absent".into()) };

        let error =
            seed_srt(&source, &install, &verify).expect_err("seeding from a missing source fails");

        let message = error.to_string();
        assert!(
            message.contains(&source.display().to_string()),
            "the error names the source: {message}"
        );
        assert!(
            message.contains("gobby install srt"),
            "the error names the fix: {message}"
        );
        assert!(
            fs::symlink_metadata(&install).is_err(),
            "no install is created from a missing source"
        );
    }

    #[test]
    fn seed_srt_replaces_a_partial_install_and_a_stale_staging_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = make_source(tmp.path());
        let install = install_target(tmp.path());
        fs::create_dir_all(&install).expect("create the partial install");
        fs::write(install.join("junk"), b"partial").expect("write the junk file");
        let stale = install
            .parent()
            .expect("install parent")
            .join(".9.9.9.seed-stale");
        fs::create_dir_all(&stale).expect("create the stale staging directory");
        fs::write(stale.join("leftover"), b"stale").expect("write the stale file");
        let before = snapshot(&source);
        let verify = |path: &Path| -> Result<(), String> {
            match fs::read(path.join("receipt.json")) {
                Ok(bytes) if bytes == RECEIPT => Ok(()),
                _ => Err("no matching receipt".into()),
            }
        };

        let result = seed_srt(&source, &install, &verify);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            result.expect("a partial install is replaced by a verified copy");
            assert!(
                fs::symlink_metadata(install.join("junk")).is_err(),
                "the partial install's junk file is gone"
            );
            assert_eq!(snapshot(&install), before, "the install matches the source");
            assert!(
                staging_siblings(&install).is_empty(),
                "stale and fresh staging directories are removed: {:?}",
                staging_siblings(&install)
            );
        }));
        restore_writable(tmp.path());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn seed_srt_fails_clearly_when_verify_refuses_the_copy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = make_source(tmp.path());
        let install = install_target(tmp.path());
        let verify = |_: &Path| -> Result<(), String> { Err("checksum mismatch".into()) };

        let result = seed_srt(&source, &install, &verify);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let message = result.expect_err("a refused copy fails").to_string();
            assert!(
                message.contains(&source.display().to_string()),
                "the error names the source: {message}"
            );
            assert!(
                message.contains("gobby install srt"),
                "the error names the fix: {message}"
            );
            assert!(
                message.contains("checksum mismatch"),
                "the error carries verify's reason: {message}"
            );
        }));
        restore_writable(tmp.path());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}
