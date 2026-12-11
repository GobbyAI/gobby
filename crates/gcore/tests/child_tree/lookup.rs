//! The Apple launcher's search for a bare program name, as `_posixsubprocess` searches: the
//! child's own `PATH`, each entry resolved from the child's working directory, every entry tried,
//! and the first error other than a missing entry reported, so a found file that cannot run keeps
//! its own error number.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::adapter::owned::{ChildError, ChildSpec, OwnedChild, OwnerLoss, Watchdog};
use super::adapter::{EnvPolicy, ProviderEnvironment};
use super::fixture;
use super::one_shot::Reports;

fn reap_tree() -> OwnerLoss {
    OwnerLoss::ReapTree {
        watchdog: Watchdog::new(fixture()),
    }
}

/// Writes `contents` to `dir/name` with `mode`, creating `dir`.
fn place(dir: &Path, name: &str, contents: &[u8], mode: u32) {
    std::fs::create_dir_all(dir).expect("a search directory");
    let file = dir.join(name);
    std::fs::write(&file, contents).expect("write a search entry");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).expect("set its mode");
}

/// A runnable script that leaves `marker` when it runs.
fn runnable(marker: &Path) -> Vec<u8> {
    format!("#!/bin/sh\n: > '{}'\n", marker.display()).into_bytes()
}

/// A 64-bit Mach-O header for a CPU this machine does not run, padded to one page.
fn foreign_binary() -> Vec<u8> {
    let mut header = Vec::new();
    for word in [0xfeed_facf_u32, 0x0100_0012, 0, 2, 0, 0, 0, 0] {
        header.extend_from_slice(&word.to_le_bytes());
    }
    header.resize(4096, 0);
    header
}

/// Launches `program` from `cwd` with only `PATH` set, and waits for a launched child to exit
/// successfully. Returns the OS error number of a failed launch.
async fn launch(program: impl Into<OsString>, cwd: &Path, path: &str) -> Result<(), Option<i32>> {
    let overlay: ProviderEnvironment = [(OsString::from("PATH"), OsString::from(path))]
        .into_iter()
        .collect();
    let spec = ChildSpec::new(program, cwd).env(
        ProviderEnvironment::new(),
        EnvPolicy::Clear {
            allow: &[],
            overlay,
        },
    );
    match OwnedChild::spawn_reporting(spec, reap_tree()).await {
        Ok(mut child) => {
            let status = child.wait().await.expect("the launched child's status");
            assert!(status.success(), "a found script failed: {status:?}");
            Ok(())
        }
        Err(failure) => {
            let expected = if failure.os == Some(libc::ENOENT) {
                matches!(failure.error, ChildError::ExecutableNotFound)
            } else {
                matches!(failure.error, ChildError::LaunchFailed)
            };
            assert!(
                expected,
                "a failed search with {:?} was classed {:?}",
                failure.os, failure.error
            );
            Err(failure.os)
        }
    }
}

#[tokio::test]
async fn a_bare_name_searches_the_child_path_and_keeps_each_found_files_error() {
    let reports = Reports::new();
    let root = reports.path();
    let bin = root.join("bin");
    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).expect("an empty search directory");
    let marker = |name: &str| root.join(format!("{name}.ran"));
    let path = bin.display().to_string();

    // Found on the child's PATH, which the parent's does not name.
    place(&bin, "s13-run", &runnable(&marker("run")), 0o755);
    assert_eq!(
        launch("s13-run", root, &path).await,
        Ok(()),
        "a name on the child PATH"
    );
    assert!(
        marker("run").exists(),
        "the script found on the child PATH did not run"
    );

    // A relative entry and an empty entry are both resolved from the child's working directory.
    place(
        &root.join("rel"),
        "s13-rel",
        &runnable(&marker("rel")),
        0o755,
    );
    assert_eq!(
        launch("s13-rel", root, "rel").await,
        Ok(()),
        "a relative PATH entry"
    );
    assert!(
        marker("rel").exists(),
        "the script under a relative entry did not run"
    );
    place(root, "s13-cwd", &runnable(&marker("cwd")), 0o755);
    let with_empty = format!("{}:", empty.display());
    assert_eq!(
        launch("s13-cwd", root, &with_empty).await,
        Ok(()),
        "an empty PATH entry"
    );
    assert!(
        marker("cwd").exists(),
        "the script under an empty entry did not run"
    );

    // Nothing by that name anywhere.
    assert_eq!(
        launch("s13-missing", root, &path).await,
        Err(Some(libc::ENOENT)),
        "missing"
    );

    // Found, but only without execute permission.
    place(&bin, "s13-plain", &runnable(&marker("plain")), 0o644);
    assert_eq!(
        launch("s13-plain", root, &path).await,
        Err(Some(libc::EACCES)),
        "plain file"
    );
    assert!(
        !marker("plain").exists(),
        "a file without execute permission ran"
    );

    // Found but unrunnable: the search reports the file's own error, as a launch by path does.
    place(&bin, "s13-foreign", &foreign_binary(), 0o755);
    let by_path = launch(bin.join("s13-foreign"), root, &path).await;
    let Err(Some(own)) = by_path else {
        panic!("a foreign binary launched by path did not fail with an error number: {by_path:?}");
    };
    assert!(
        own != libc::EACCES && own != libc::ENOENT,
        "a foreign binary by path gave {own}, which does not tell it apart from a search miss"
    );
    assert_eq!(
        launch("s13-foreign", root, &path).await,
        Err(Some(own)),
        "the search replaced a found file's own error number"
    );

    // A found file the system cannot execute does not end the search: a later entry still runs.
    let unexecutable = root.join("unexecutable");
    place(
        &unexecutable,
        "s13-later",
        b": no interpreter line\n",
        0o755,
    );
    place(&bin, "s13-later", &runnable(&marker("later")), 0o755);
    let both = format!("{}:{}", unexecutable.display(), bin.display());
    assert_eq!(
        launch("s13-later", root, &both).await,
        Ok(()),
        "a later runnable entry"
    );
    assert!(
        marker("later").exists(),
        "the search stopped at an unexecutable file"
    );

    // With nothing runnable after it, that file's ENOEXEC is the answer.
    let alone = format!("{}:{}", unexecutable.display(), empty.display());
    assert_eq!(
        launch("s13-later", root, &alone).await,
        Err(Some(libc::ENOEXEC)),
        "the first found file's error was not kept"
    );
}
