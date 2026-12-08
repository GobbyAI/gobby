//! Descriptor inheritance through the launcher's own spawn sites (ruling 385cfd30). Every launch
//! runs in an owner process this test re-enters through the ignored `descriptor_owner` test,
//! whose only spawns while it launches are the launcher's (its liveness probes run after every
//! launch), so no other spawn site can put a descriptor into a report. A provider holds only its
//! standard streams, and a watchdog sees its owner's channel close while other descriptors are
//! being created at the same time.

use std::ffi::OsString;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::adapter::owned::{ChildSpec, OwnedChild, OwnerLoss, StdioSpec, Watchdog};
use super::fixture;
use super::one_shot::{GONE_LIMIT, READY_LIMIT, REAP_BUDGET, Reports, alive, within};

const MODE: &str = "GOBBY_TEST_FD_OWNER";
const DIR: &str = "GOBBY_TEST_FD_OWNER_DIR";
/// The descriptors a provider may hold: its three standard streams.
const STANDARD: &str = "0 1 2";
/// Providers the stress owner launches at once.
const PROVIDERS: usize = 8;
/// Threads that create and close socket pairs and pipes throughout the stress owner's launches.
const CREATORS: usize = 3;
/// A watchdog checks that its owner lives at least this often.
const OWNER_POLL: Duration = Duration::from_secs(1);
/// How long an owner may take to finish its mode.
const OWNER_LIMIT: Duration = Duration::from_secs(60);

fn reap_tree() -> OwnerLoss {
    OwnerLoss::ReapTree {
        watchdog: Watchdog::new(fixture()),
    }
}

/// `--fds <dir>`: a provider that reports the descriptors it started with.
fn fds_spec(dir: &Path) -> ChildSpec<'static> {
    ChildSpec::new(fixture(), dir)
        .args([OsString::from("--fds"), dir.as_os_str().to_owned()])
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Null)
        .stderr(StdioSpec::Null)
}

/// Waits up to `READY_LIMIT` for the provider reporting in `dir` to be ready.
async fn started(dir: &Path) -> bool {
    let ready = dir.join("ready");
    let wait = async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(READY_LIMIT, wait).await.is_ok()
}

/// Every provider an owner reported. Dropping it waits for each to be gone, as its watchdog
/// stops it once the owner is gone, and kills any still alive, so a failure leaves nothing.
struct Leaders(Vec<i32>);

impl Drop for Leaders {
    fn drop(&mut self) {
        let limit = OWNER_POLL + GONE_LIMIT + REAP_BUDGET;
        within(limit, || self.0.iter().all(|&pid| !alive(pid)));
        for &pid in &self.0 {
            if alive(pid) {
                // SAFETY: a plain signal to a provider this test's owner reported.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// Runs the owner in `mode` until it exits by itself, bounded by `OWNER_LIMIT`, and asserts it
/// succeeded. Returns the providers it reported, in `<dir>/<name>/leader.pid`.
fn run_owner(mode: &str, reports: &Reports) -> Leaders {
    let mut owner = Command::new(std::env::current_exe().expect("this test binary"))
        .args([
            "descriptors::descriptor_owner",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(MODE, mode)
        .env(DIR, reports.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("owner starts");
    let mut status = None;
    within(OWNER_LIMIT, || {
        status = owner.try_wait().ok().flatten();
        status.is_some()
    });
    if status.is_none() {
        let _ = owner.kill();
        let _ = owner.wait();
    }
    let leaders = std::fs::read_dir(reports.path())
        .expect("the reports directory")
        .filter_map(|entry| {
            let path = entry.ok()?.path().join("leader.pid");
            std::fs::read_to_string(path).ok()?.trim().parse().ok()
        })
        .collect();
    let leaders = Leaders(leaders);
    assert!(
        status.is_some_and(|status| status.success()),
        "the {mode} owner failed or never finished: {status:?}"
    );
    leaders
}

/// Not a test: the owner `run_owner` starts. It does nothing unless its environment names a mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "re-entered as the launching owner by the descriptor tests"]
async fn descriptor_owner() {
    let (Ok(mode), Some(dir)) = (std::env::var(MODE), std::env::var_os(DIR)) else {
        return;
    };
    let dir = PathBuf::from(dir);
    match mode.as_str() {
        "window" => window(&dir).await,
        "stress" => stress(&dir).await,
        _ => panic!("unknown owner mode {mode}"),
    }
}

/// Holds a pipe whose write end may be inherited, as any descriptor is between its creation and
/// `FD_CLOEXEC` where creation cannot set it atomically, launches a provider, then closes the
/// write end. Reports in `window.eof` whether the read end then reached its end (`eof`) or a
/// launched process still held the write end (`held`).
async fn window(dir: &Path) {
    let mut ends = [0; 2];
    // SAFETY: `pipe` writes two new descriptors into `ends`; neither is close-on-exec.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0, "pipe");
    // SAFETY: both descriptors were just created and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    // SAFETY: only the read end's status flags change.
    assert_eq!(
        unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0,
        "nonblocking read end"
    );
    let provider = dir.join("window");
    std::fs::create_dir(&provider).expect("provider directory");
    let child = OwnedChild::spawn(fds_spec(&provider), reap_tree())
        .await
        .unwrap_or_else(|error| panic!("window launch failed: {error}"));
    assert!(started(&provider).await, "the provider never became ready");
    drop(write);
    let mut reader = std::fs::File::from(read);
    let eof = within(GONE_LIMIT, || matches!(reader.read(&mut [0_u8; 1]), Ok(0)));
    std::fs::write(dir.join("window.eof"), if eof { "eof" } else { "held" })
        .expect("report the read end");
    drop(child);
}

/// While `CREATORS` threads create and close socket pairs and pipes, launches `PROVIDERS`
/// providers at once, each reporting in `p<index>`. Then drops half the handles one by one while
/// the rest stay held, and reports in `stress.held` each index whose provider outlived its
/// dropped handle (space-separated; empty when none did).
async fn stress(dir: &Path) {
    let stop = Arc::new(AtomicBool::new(false));
    let creators: Vec<_> = (0..CREATORS)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drop(UnixStream::pair());
                    drop(std::io::pipe());
                }
            })
        })
        .collect();

    let mut launches = tokio::task::JoinSet::new();
    for index in 0..PROVIDERS {
        let provider = dir.join(format!("p{index}"));
        std::fs::create_dir(&provider).expect("provider directory");
        launches.spawn(async move {
            let child = OwnedChild::spawn(fds_spec(&provider), reap_tree()).await;
            (index, child)
        });
    }
    let mut children: Vec<Option<OwnedChild>> = (0..PROVIDERS).map(|_| None).collect();
    while let Some(launched) = launches.join_next().await {
        let (index, child) = launched.expect("a launch task");
        let child = child.unwrap_or_else(|error| panic!("launch {index} failed: {error}"));
        children[index] = Some(child);
    }
    for index in 0..PROVIDERS {
        let provider = dir.join(format!("p{index}"));
        assert!(
            started(&provider).await,
            "provider {index} never became ready"
        );
    }

    let mut held = Vec::new();
    for (index, child) in children.iter_mut().enumerate().take(PROVIDERS / 2) {
        let leader: i32 = std::fs::read_to_string(dir.join(format!("p{index}/leader.pid")))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .expect("a reported leader");
        drop(child.take());
        if !within(GONE_LIMIT + REAP_BUDGET, || !alive(leader)) {
            held.push(index.to_string());
        }
    }
    std::fs::write(dir.join("stress.held"), held.join(" ")).expect("report the dropped trees");

    stop.store(true, Ordering::Relaxed);
    for creator in creators {
        creator.join().expect("a creator thread");
    }
    drop(children);
}

/// Red until the launcher's Apple spawn sites close every descriptor they do not name: a
/// descriptor left inheritable in the owner reaches the watchdog and its provider.
#[cfg(target_vendor = "apple")]
#[test]
fn an_inheritable_owner_descriptor_reaches_no_watchdog_or_provider() {
    let reports = Reports::new();
    let _leaders = run_owner("window", &reports);
    assert_eq!(
        reports.read("window/fds").as_deref(),
        Some(STANDARD),
        "the provider started with descriptors beyond its standard streams"
    );
    assert_eq!(
        reports.read("window.eof").as_deref(),
        Some("eof"),
        "a launched process kept the owner's inheritable pipe end open"
    );
}

/// Probabilistic before the fix on Apple targets, where std creates pipes and socket pairs
/// first and marks them close-on-exec after: a launch in that window passes them on.
#[test]
fn concurrent_descriptor_creation_reaches_no_provider_and_dropped_handles_still_reap() {
    let reports = Reports::new();
    let _leaders = run_owner("stress", &reports);
    for index in 0..PROVIDERS {
        assert_eq!(
            reports.read(&format!("p{index}/fds")).as_deref(),
            Some(STANDARD),
            "provider {index} started with descriptors beyond its standard streams"
        );
    }
    assert_eq!(
        reports.read("stress.held").as_deref(),
        Some(""),
        "a dropped handle's tree outlived it while other launches held descriptors"
    );
}
