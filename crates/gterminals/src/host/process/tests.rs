use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::{MissedTickBehavior, interval, timeout};

use super::super::tests::{FIXTURE_EXIT_TIMEOUT, kill_and_reap_fixture, wait_for_fixture_exit};
use super::{HostFailure, digest_hex, process_is_host};

#[cfg(target_os = "macos")]
#[test]
fn process_region_path_info_matches_the_darwin_sdk_layout() {
    use super::ProcessRegionWithPath;
    use std::mem::{offset_of, size_of};

    assert_eq!(size_of::<ProcessRegionWithPath>(), 1272);
    assert_eq!(offset_of!(ProcessRegionWithPath, address), 80);
    assert_eq!(offset_of!(ProcessRegionWithPath, size), 88);
    assert_eq!(offset_of!(ProcessRegionWithPath, vnode), 96);
}

#[cfg(target_os = "macos")]
#[test]
fn executable_regions_name_the_text_vnode_only_when_unambiguous() {
    use super::sole_named_identity;

    let text = b"/images/gterm-pin".to_vec();
    let one_vnode = vec![
        (b"/usr/lib/dyld".to_vec(), (1, 7)),
        (text.clone(), (1, 42)),
        (text.clone(), (1, 42)),
    ];
    assert_eq!(sole_named_identity(&one_vnode, &text), Some((1, 42)));
    let two_vnodes = vec![(text.clone(), (1, 42)), (text.clone(), (1, 43))];
    assert_eq!(
        sole_named_identity(&two_vnodes, &text),
        None,
        "two vnodes under the text name are ambiguous"
    );
    assert_eq!(sole_named_identity(&one_vnode, b"/images/other"), None);
}

/// Replays scripted kernel answers through `agreed_text_identity`, counting text-path reads.
#[cfg(target_os = "macos")]
fn agree_on(
    reported: &[&[u8]],
    regions: &[Option<(u32, u64)>],
) -> (std::io::Result<Option<(u32, u64)>>, usize) {
    use super::agreed_text_identity;

    let mut reported = reported.iter();
    let mut regions = regions.iter();
    let mut reads = 0;
    let identity = agreed_text_identity(
        || {
            reads += 1;
            Ok(Some(reported.next().expect("scripted text path").to_vec()))
        },
        |_| Ok(*regions.next().expect("scripted region scan")),
    );
    (identity, reads)
}

#[cfg(target_os = "macos")]
#[test]
fn text_identity_rereads_until_the_queries_agree() {
    let (alias, pin): (&[u8], &[u8]) = (b"/dir/gterm", b"/images/gterm-pin");
    // Round 1: the region carries the other alias; round 2 agrees.
    let (identity, reads) = agree_on(&[alias, alias, pin, pin], &[None, Some((1, 42))]);
    assert_eq!(identity.unwrap(), Some((1, 42)));
    assert_eq!(reads, 4);
    // A name that changes across the scan is not adopted, even with a region match.
    let (identity, _) = agree_on(&[alias, pin, pin, pin], &[Some((1, 9)), Some((1, 42))]);
    assert_eq!(identity.unwrap(), Some((1, 42)));
}

#[cfg(target_os = "macos")]
#[test]
fn text_identity_adopts_nothing_after_three_disagreeing_rounds() {
    let alias: &[u8] = b"/dir/gterm";
    let (identity, reads) = agree_on(&[alias; 6], &[None, None, None]);
    assert_eq!(identity.unwrap(), None);
    assert_eq!(reads, 6, "three rounds of two reads, then refusal");
}

/// Serializes fixture signing: concurrent codesign runs under the default parallel test
/// threads intermittently fail or time out, which fails a test before it checks anything.
#[cfg(target_os = "macos")]
static FIXTURE_SIGNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Copies the shell to `<dir>/gterm`, signed like the host_lifecycle fixture.
async fn named_gterm(dir: &Path) -> PathBuf {
    let binary = dir.join("gterm");
    // macOS /bin/sh launches another executable, changing the process name.
    std::fs::copy("/bin/bash", &binary).unwrap();
    #[cfg(target_os = "macos")]
    {
        let _signing = FIXTURE_SIGNING.lock().await;
        let mut child = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&binary)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn gterm fixture signing");
        let status = wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
            .await
            .expect("wait for gterm fixture signing");
        assert!(
            status.success(),
            "gterm fixture executable must be signed before launch"
        );
    }
    binary
}

#[tokio::test]
async fn live_gterm_is_the_host() {
    let dir = TempDir::new().unwrap();
    // A copied multicall coreutils binary can dispatch by its new name.
    // A shell builtin blocks without spawning another process.
    let mut child = Command::new(named_gterm(dir.path()).await)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let observed = process_is_host(child.id().expect("spawned fixture PID"), dir.path()).await;
    kill_and_reap_fixture(&mut child)
        .await
        .expect("reap live gterm fixture");
    assert!(observed.unwrap(), "a live gterm process is the host");
}

#[tokio::test]
async fn live_pinned_gterm_requires_matching_directory_name_and_digest() {
    let socket_dir = TempDir::new().unwrap();
    let images = socket_dir.path().join("gterm-images");
    std::fs::create_dir(&images).unwrap();
    let source = named_gterm(socket_dir.path()).await;
    let digest = digest_hex(&Sha256::digest(std::fs::read(&source).unwrap()));
    let foreign_dir = TempDir::new().unwrap();
    let foreign_images = foreign_dir.path().join("gterm-images");
    std::fs::create_dir(&foreign_images).unwrap();

    for (binary, expected) in [
        (images.join(format!("gterm-{digest}")), true),
        (images.join("gterm-abc"), false),
        (images.join(format!("gterm-{}", "g".repeat(64))), false),
        (images.join(format!("gterm-{}", "A".repeat(64))), false),
        (images.join(format!("gterm-{digest}-extra")), false),
        (images.join(format!("gterm-{}", "0".repeat(64))), false),
        (foreign_images.join(format!("gterm-{digest}")), false),
    ] {
        // Give each exact launch path its own executable inode.
        std::fs::copy(&source, &binary).unwrap();
        let mut child = Command::new(&binary)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let observed =
            process_is_host(child.id().expect("spawned fixture PID"), socket_dir.path()).await;
        kill_and_reap_fixture(&mut child)
            .await
            .expect("reap pinned gterm fixture");
        assert_eq!(observed.unwrap(), expected, "{}", binary.display());
    }
}

#[tokio::test]
async fn live_pinned_gterm_refuses_replacement_with_identical_bytes() {
    let observed = observe_changed_pin(|pin, _source| {
        let replacement = pin.with_extension("replacement");
        std::fs::copy(pin, &replacement).unwrap();
        std::fs::rename(replacement, pin).unwrap();
    })
    .await;
    assert!(
        observed.as_ref().is_ok_and(|verified| !verified),
        "a replacement inode must refuse live identity: {observed:?}"
    );
}

#[tokio::test]
async fn live_pinned_gterm_refuses_a_renamed_pin() {
    let observed = observe_changed_pin(|pin, _source| {
        std::fs::rename(pin, pin.with_file_name("retired-gterm")).unwrap();
    })
    .await;
    assert!(
        observed.as_ref().is_ok_and(|verified| !verified),
        "a renamed pin must refuse live identity: {observed:?}"
    );
}

#[tokio::test]
async fn live_pinned_gterm_refuses_an_unlinked_pin() {
    let observed = observe_changed_pin(|pin, _source| {
        std::fs::remove_file(pin).unwrap();
    })
    .await;
    assert!(
        !observed.unwrap(),
        "an unlinked pin must refuse live identity"
    );
}

#[tokio::test]
async fn live_pinned_gterm_accepts_installed_hard_link_alias() {
    let observed = observe_changed_pin(|_pin, source| {
        // Darwin can report this name for the text vnode after the lookup.
        assert!(std::fs::metadata(source).unwrap().is_file());
        eprintln!("looked up installed hard link {}", source.display());
    })
    .await;
    assert!(
        observed.unwrap(),
        "the installed link shares the live pin inode"
    );
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn procfs_pin_refuses_replacement_after_executable_path_lookup() {
    use super::{digest_matches, verify_procfs_pin};

    let socket_dir = TempDir::new().unwrap();
    let images = socket_dir.path().join("gterm-images");
    std::fs::create_dir(&images).unwrap();
    let source = named_gterm(socket_dir.path()).await;
    let digest = digest_hex(&Sha256::digest(std::fs::read(&source).unwrap()));
    let pin = images.join(format!("gterm-{digest}"));
    std::fs::hard_link(&source, &pin).unwrap();
    let mut child = Command::new(&pin)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().expect("spawned fixture PID");
    let proc_exe = PathBuf::from(format!("/proc/{pid}/exe"));
    let resolved = std::fs::read_link(&proc_exe).unwrap();
    let before = verify_procfs_pin(&proc_exe, &resolved, &digest);
    let replacement = pin.with_extension("replacement");
    std::fs::copy(&pin, &replacement).unwrap();
    std::fs::rename(replacement, &pin).unwrap();
    let still_executing_original = digest_matches(std::fs::File::open(&proc_exe).unwrap(), &digest);
    let after = verify_procfs_pin(&proc_exe, &resolved, &digest);
    kill_and_reap_fixture(&mut child)
        .await
        .expect("reap procfs pin fixture");
    assert_eq!(resolved, pin);
    assert!(
        before.unwrap(),
        "the original pin matches the live descriptor"
    );
    assert!(
        still_executing_original.unwrap(),
        "the live digest still matches"
    );
    assert!(!after.unwrap(), "a replacement pin inode must refuse");
}

async fn observe_changed_pin(change: impl FnOnce(&Path, &Path)) -> Result<bool, HostFailure> {
    let socket_dir = TempDir::new().unwrap();
    let images = socket_dir.path().join("gterm-images");
    std::fs::create_dir(&images).unwrap();
    let source = named_gterm(socket_dir.path()).await;
    let digest = digest_hex(&Sha256::digest(std::fs::read(&source).unwrap()));
    let pin = images.join(format!("gterm-{digest}"));
    std::fs::hard_link(&source, &pin).unwrap();
    let mut child = Command::new(&pin)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().expect("spawned fixture PID");
    let before = process_is_host(pid, socket_dir.path()).await;
    change(&pin, &source);
    let after = process_is_host(pid, socket_dir.path()).await;
    let exited = child.try_wait().unwrap();
    if exited.is_none() {
        kill_and_reap_fixture(&mut child)
            .await
            .expect("reap changed-pin fixture");
    }
    let report = format!(
        "exit={exited:?} signal={:?} before={before:?} after={after:?} stderr={:?}",
        exited.and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status)),
        fixture_stderr(&mut child).await,
    );
    assert!(
        before.as_ref().is_ok_and(|verified| *verified),
        "the original executable pin is valid: {report}"
    );
    assert!(
        exited.is_none(),
        "the pin change keeps the fixture alive: {report}"
    );
    after
}

#[tokio::test]
async fn live_pinned_gterm_survives_promotion_of_its_installed_alias() {
    let observed = observe_changed_pin(|_pin, source| {
        // Promotion renames a new inode over the installed name; then the name goes away.
        let staged = source.with_file_name(".gterm.new");
        std::fs::copy("/bin/bash", &staged).unwrap();
        std::fs::rename(&staged, source).unwrap();
        std::fs::remove_file(source).unwrap();
    })
    .await;
    assert!(
        observed.as_ref().is_ok_and(|verified| *verified),
        "the live pin inode stays the host after its installed alias is replaced: {observed:?}"
    );
}

/// Reads whatever the fixture wrote to its piped stderr before it exited or was reaped.
async fn fixture_stderr(child: &mut tokio::process::Child) -> String {
    use tokio::io::AsyncReadExt;

    let mut text = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = timeout(FIXTURE_EXIT_TIMEOUT, stderr.read_to_string(&mut text)).await;
    }
    text
}

#[tokio::test]
async fn gterm_stays_the_host_after_its_binary_is_replaced_and_unlinked() {
    let dir = TempDir::new().unwrap();
    let binary = named_gterm(dir.path()).await;
    let mut child = Command::new(&binary)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Promotion renames a new inode over the name; then the name goes away too.
    let staged = dir.path().join(".gterm.new");
    std::fs::copy("/bin/bash", &staged).unwrap();
    std::fs::rename(&staged, &binary).unwrap();
    std::fs::remove_file(&binary).unwrap();
    let observed = process_is_host(child.id().expect("spawned fixture PID"), dir.path()).await;
    kill_and_reap_fixture(&mut child)
        .await
        .expect("reap unlinked gterm fixture");
    assert!(
        observed.unwrap(),
        "a live gterm whose executable was replaced is still the host"
    );
}

#[tokio::test]
async fn reaped_gterm_is_not_the_host() {
    let dir = TempDir::new().unwrap();
    let mut child = Command::new(named_gterm(dir.path()).await)
        .args(["-c", "exit 0"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().expect("spawned fixture PID");
    wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
        .await
        .expect("wait for fixture exit and reap");
    assert!(
        !process_is_host(pid, dir.path()).await.unwrap(),
        "a dead pid is not the host"
    );
}

#[tokio::test]
async fn zombie_gterm_is_not_the_host() {
    let dir = TempDir::new().unwrap();
    let mut child = Command::new(named_gterm(dir.path()).await)
        .args(["-c", "exit 0"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let raw_pid = child.id().expect("spawned fixture PID");
    let pid = Pid::from_raw(i32::try_from(raw_pid).unwrap()).unwrap();
    // Observe the exit without reaping, so the identity check sees a zombie.
    let exited = timeout(FIXTURE_EXIT_TIMEOUT, async {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let mut poll = interval(Duration::from_millis(10));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            poll.tick().await;
            match waitid(WaitId::Pid(pid), options) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error),
            }
        }
    })
    .await;
    if !matches!(exited, Ok(Ok(()))) {
        kill_and_reap_fixture(&mut child)
            .await
            .expect("clean up failed zombie fixture");
    }
    exited
        .expect("gterm fixture did not exit within 10s")
        .expect("observe unreaped fixture exit");
    let observed = process_is_host(raw_pid, dir.path()).await;
    wait_for_fixture_exit(&mut child, FIXTURE_EXIT_TIMEOUT)
        .await
        .expect("reap observed zombie fixture");
    assert!(!observed.unwrap(), "a zombie gterm is not the host");
}

#[tokio::test]
async fn live_process_with_another_name_is_not_the_host() {
    let dir = TempDir::new().unwrap();
    assert!(
        !process_is_host(std::process::id(), dir.path())
            .await
            .unwrap(),
        "the test binary is not named gterm"
    );
}
