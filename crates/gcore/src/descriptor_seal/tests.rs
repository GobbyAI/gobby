use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use super::*;

/// A descriptor above 2 with close-on-exec clear, as a leaked handle would be.
fn leaked_descriptor() -> OwnedFd {
    let file = tempfile::tempfile().expect("temporary file");
    // SAFETY: dup returns a fresh descriptor, without FD_CLOEXEC, that this OwnedFd then owns.
    let raw = unsafe { libc::dup(file.as_raw_fd()) };
    assert!(raw > 2, "dup gave {raw}");
    // SAFETY: `raw` is open and owned by nothing else.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

/// Whether a child sealed with `fast` still sees `fd` after exec.
fn child_sees(fd: &OwnedFd, fast: FastPath) -> bool {
    run_sealed(fd, seal_plan().expect("seal plan"), fast).expect("sealed child")
}

/// Spawns a child sealed through `plan` and `fast`; Ok says whether it still saw `fd`.
fn run_sealed(fd: &OwnedFd, mut plan: SealPlan, fast: FastPath) -> std::io::Result<bool> {
    let raw = fd.as_raw_fd();
    let mut command = Command::new("/bin/sh");
    command.args(["-c", &format!("test -e /dev/fd/{raw}")]);
    // SAFETY: the closure runs in the fork child and only seals through the parent's plan.
    unsafe {
        command.pre_exec(move || seal_inherited_descriptors_with(&mut plan, fast));
    }
    Ok(command.status()?.success())
}

fn plan_without_descriptor_directory() -> SealPlan {
    let root = tempfile::tempdir().expect("temporary root");
    seal_plan_in(&root.path().join("no-fd-dir")).expect("plan without a descriptor directory")
}

fn children_cpu_time() -> Duration {
    // SAFETY: an all-zero rusage is a valid value for getrusage to overwrite.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is valid and writable.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) },
        0
    );
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}

#[test]
fn the_fast_path_seals_a_leaked_descriptor() {
    let fd = leaked_descriptor();
    assert!(!child_sees(&fd, FastPath::Use));
}

#[test]
fn the_forced_fallback_seals_a_leaked_descriptor() {
    let fd = leaked_descriptor();
    assert!(!child_sees(&fd, FastPath::Refuse));
}

/// A refused fast path really runs the full-range scan: at a soft limit of a million, that scan
/// costs the child a few hundred milliseconds of CPU (about 0.3 s on a developer Mac), where the
/// fast path costs a few. The measure is the child's own CPU time, which host load does not
/// stretch. Nextest runs each test in its own process, so the raised limit stays here.
#[test]
fn a_refused_fast_path_runs_the_full_scan() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for getrlimit to fill.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    if limit.rlim_max < 1 << 20 {
        eprintln!(
            "hard descriptor limit {} is below 2^20; nothing to measure",
            limit.rlim_max
        );
        return;
    }
    limit.rlim_cur = 1 << 20;
    // SAFETY: `limit` is initialized and its soft value does not exceed its hard value.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let fd = leaked_descriptor();
    let before = children_cpu_time();
    assert!(!child_sees(&fd, FastPath::Refuse));
    let spent = children_cpu_time().saturating_sub(before);
    assert!(
        spent >= Duration::from_millis(50),
        "a refused fast path at soft limit 2^20 spent only {spent:?} of child CPU time"
    );
}

/// Without a readable descriptor directory the soft limit is no proven bound, since descriptors
/// opened before the limit was lowered sit above it. The fallback scan would miss them, so a
/// child that needs it fails to spawn.
#[test]
fn an_unproven_bound_refuses_the_fallback_scan() {
    let fd = leaked_descriptor();
    let outcome = run_sealed(&fd, plan_without_descriptor_directory(), FastPath::Refuse);
    let error = outcome.expect_err("a fallback over an unproven bound must fail the spawn");
    assert_eq!(error.raw_os_error(), Some(libc::ENOTRECOVERABLE), "{error}");
}

/// A plan made as production makes it, after every descriptor the test opens, then marked
/// unproven. Its listing holds the open descriptors plus the headroom, so the few the spawn
/// itself adds (std's exec-error pipe) fit; nextest runs this test alone in its process, so no
/// other thread opens descriptors meanwhile.
fn unproven_plan() -> SealPlan {
    let mut plan = seal_plan().expect("seal plan");
    plan.proven = false;
    plan
}

/// Whether this host offers the fast path: on macOS, a descriptor listing of this process that
/// succeeds within `plan`'s buffer size.
#[cfg(target_os = "macos")]
fn fast_path_available(plan: &SealPlan) -> bool {
    let mut listing = plan.listing.clone();
    let Ok(room) = libc::c_int::try_from(std::mem::size_of_val(listing.as_slice())) else {
        return false;
    };
    // SAFETY: proc_pidinfo writes at most `room` bytes into `listing`, which holds that many.
    let filled = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            listing.as_mut_ptr().cast(),
            room,
        )
    };
    // The spawn opens descriptors of its own (std's exec-error pipe) before the child lists, so
    // the listing must leave that many slots free, whatever the plan's enumeration observed.
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    filled > 0 && filled.unsigned_abs() as usize + SPAWN_DESCRIPTOR_SLACK * entry < room as usize
}

/// Descriptors a spawn may open between the parent's probe and the child's listing, with margin.
#[cfg(target_os = "macos")]
const SPAWN_DESCRIPTOR_SLACK: usize = 16;

/// Whether this host offers the fast path: Linux `close_range` only where the kernel and any
/// seccomp filter allow it, probed on a range that holds no descriptor.
#[cfg(target_os = "linux")]
fn fast_path_available(_plan: &SealPlan) -> bool {
    // SAFETY: the range holds only the highest descriptor number, which nothing has open, so the
    // call changes no descriptor's flags.
    let outcome = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            u32::MAX,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    outcome == 0
}

/// Whether this host offers the fast path: no other Unix has one.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn fast_path_available(_plan: &SealPlan) -> bool {
    false
}

/// The fast path needs no bound, so an unproven plan still seals through it.
#[test]
fn an_unproven_bound_still_seals_through_the_fast_path() {
    let fd = leaked_descriptor();
    let plan = unproven_plan();
    if !fast_path_available(&plan) {
        eprintln!("this host refuses the fast path; the refusal test covers the unproven bound");
        return;
    }
    let outcome = run_sealed(&fd, plan, FastPath::Use);
    assert!(!outcome.expect("fast-path child"));
}

/// A host without a readable descriptor directory still makes a plan, keeping the soft-limit
/// bound for reference; the fallback refuses it as unproven.
#[test]
fn an_unreadable_descriptor_directory_still_makes_a_plan() {
    let missing = tempfile::tempdir()
        .expect("temporary root")
        .path()
        .join("no-fd-dir");
    let plan = seal_plan_in(&missing);
    assert!(
        plan.is_ok(),
        "a plan without {}: {:?}",
        missing.display(),
        plan.err()
    );
    // SAFETY: sysconf reads the current process limit and takes no pointers.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    assert_eq!(i64::from(plan.expect("plan").bound), limit);
}
