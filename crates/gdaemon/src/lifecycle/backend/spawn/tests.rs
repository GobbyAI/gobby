use super::*;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;

/// Visited descriptor numbers the forked child reports, beyond which it only counts.
const VISIT_RECORD: usize = 64;
/// Report slots before the visited numbers: visit count, bound, then one flag word per probe.
const REPORT_HEADER: usize = 2 + PROBES;
const REPORT_LEN: usize = REPORT_HEADER + VISIT_RECORD;
/// Descriptors whose flags the child reads back after sealing.
const PROBES: usize = 3;
/// A number no test opens, which sealing must leave unvisited when it walks the open list.
const CLOSED: i32 = 700;
/// A number above the listing's capacity, so a listing that scanned table slots would miss it.
const ABOVE_CAPACITY: i32 = 5000;

/// Serializes this module's tests that open descriptors and fork, so in a shared test process
/// (plain `cargo test`) no test here forks while another test here holds its probes open. Forks
/// elsewhere in the crate take no lock, so only nextest's process per test isolates them fully.
static FORKING: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn forking() -> std::sync::MutexGuard<'static, ()> {
    FORKING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What one forked child saw while it sealed its descriptors.
struct SealReport {
    visits: i64,
    bound: i64,
    probe_flags: [i64; PROBES],
    visited: Vec<i64>,
}

/// Raise the soft open-file limit as far as the host allows: the hard limit, else 1048576.
///
/// macOS refuses an unlimited soft limit, so 1048576 is tried when the hard limit is unlimited
/// or refused. A refusal leaves the limit as it was; the callers assert the bound they got.
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes into the owned struct it is given.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let mut targets = vec![1_048_576.min(limit.rlim_max)];
    if limit.rlim_max != libc::RLIM_INFINITY {
        targets.insert(0, limit.rlim_max);
    }
    for target in targets {
        if target <= limit.rlim_cur {
            return;
        }
        let raised = libc::rlimit {
            rlim_cur: target,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: setrlimit reads the owned struct it is given.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            return;
        }
    }
}

/// Duplicate `source` onto `target` without close-on-exec, after checking `target` is free.
fn inheritable_at(source: &std::fs::File, target: i32) -> io::Result<OwnedFd> {
    // SAFETY: F_GETFD only reads the flags of an integer descriptor.
    assert!(
        unsafe { libc::fcntl(target, libc::F_GETFD) } < 0,
        "descriptor {target} is already open in the test process"
    );
    // SAFETY: dup2 duplicates a live owned descriptor onto a free number; the result is owned
    // below and, unlike F_DUPFD_CLOEXEC, survives exec.
    let raw = unsafe { libc::dup2(source.as_raw_fd(), target) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful duplication returned a new, unowned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Fork `/usr/bin/true` through `Command::pre_exec`, seal below `bound` there with a counting
/// seal, and read back the visit count, the first visited numbers and the flags of `probes`
/// through a pipe.
fn seal_in_forked_child(probes: [i32; PROBES], bound: i32) -> io::Result<SealReport> {
    let mut ends = [0; 2];
    // SAFETY: pipe writes two new descriptors into the owned array.
    if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both numbers are new descriptors that nothing else owns.
    let (reader, writer) =
        unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    let write_fd = writer.as_raw_fd();
    let mut command = std::process::Command::new("/usr/bin/true");
    // SAFETY: the closure runs only in the fork child. It touches stack arrays and captured
    // integers and calls only async-signal-safe descriptor operations.
    unsafe {
        command.pre_exec(move || {
            let mut report = [0_i64; REPORT_LEN];
            let mut visits = 0_usize;
            seal_inherited_descriptors_with(bound, |fd| {
                if let Some(slot) = report.get_mut(REPORT_HEADER + visits) {
                    *slot = fd.into();
                }
                visits += 1;
                seal_descriptor(fd)
            })?;
            report[0] = i64::try_from(visits).unwrap_or(i64::MAX);
            report[1] = bound.into();
            for (slot, fd) in probes.into_iter().enumerate() {
                report[2 + slot] = libc::fcntl(fd, libc::F_GETFD).into();
            }
            let bytes = std::mem::size_of_val(&report);
            if libc::write(write_fd, report.as_ptr().cast(), bytes) != bytes as isize {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = command.status()?;
    assert!(status.success(), "sealed child exited with {status}");
    drop(writer);
    let mut bytes = Vec::new();
    std::fs::File::from(reader).read_to_end(&mut bytes)?;
    let words: Vec<i64> = bytes
        .chunks_exact(8)
        .map(|chunk| i64::from_ne_bytes(chunk.try_into().expect("eight-byte chunk")))
        .collect();
    assert_eq!(words.len(), REPORT_LEN, "the child wrote one whole report");
    let recorded = usize::try_from(words[0])
        .unwrap_or(usize::MAX)
        .min(VISIT_RECORD);
    Ok(SealReport {
        visits: words[0],
        bound: words[1],
        probe_flags: [words[2], words[3], words[4]],
        visited: words[REPORT_HEADER..REPORT_HEADER + recorded].to_vec(),
    })
}

/// Each probe is open and close-on-exec in the sealed child.
fn assert_probes_sealed(probes: [i32; PROBES], report: &SealReport) {
    for (fd, flags) in probes.into_iter().zip(report.probe_flags) {
        assert!(flags >= 0, "descriptor {fd} is open in the child");
        assert_ne!(
            flags & i64::from(libc::FD_CLOEXEC),
            0,
            "descriptor {fd} is close-on-exec after sealing ({} visits below bound {}, first {:?})",
            report.visits,
            report.bound,
            report.visited
        );
    }
}

/// The descriptor numbers this process has open, read from `/dev/fd`.
#[cfg(target_os = "macos")]
fn open_descriptor_count() -> io::Result<usize> {
    Ok(std::fs::read_dir("/dev/fd")?.count())
}

#[test]
fn sealing_marks_every_open_inherited_descriptor_and_skips_closed_numbers() -> io::Result<()> {
    let _forking = forking();
    raise_open_file_limit();
    let source = std::fs::File::open("/dev/null")?;
    // SAFETY: F_DUPFD duplicates a live owned descriptor onto the lowest free number >= 3,
    // without close-on-exec; the result is owned below.
    let low_raw = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD, 3) };
    if low_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful duplication returned a new, unowned descriptor.
    let low = unsafe { OwnedFd::from_raw_fd(low_raw) };
    let high = inheritable_at(&source, 900)?;
    let above = inheritable_at(&source, ABOVE_CAPACITY)?;
    // SAFETY: F_GETFD only reads the flags of an integer descriptor.
    assert!(
        unsafe { libc::fcntl(CLOSED, libc::F_GETFD) } < 0,
        "descriptor {CLOSED} must be closed for this test"
    );
    let probes = [low.as_raw_fd(), high.as_raw_fd(), above.as_raw_fd()];
    let report = seal_in_forked_child(probes, inherited_descriptor_bound()?)?;
    assert_probes_sealed(probes, &report);
    #[cfg(target_os = "macos")]
    {
        let visits = usize::try_from(report.visits).expect("a non-negative visit count");
        assert!(
            visits <= VISIT_RECORD,
            "the macOS walk visits only open descriptors, but visited {visits} numbers"
        );
        for fd in probes {
            assert!(
                report.visited.contains(&i64::from(fd)),
                "the walk visited open descriptor {fd}: {:?}",
                report.visited
            );
        }
        assert!(
            !report.visited.contains(&i64::from(CLOSED)),
            "the walk skipped closed number {CLOSED}: {:?}",
            report.visited
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_listing_is_trusted_only_when_it_lists_some_but_not_every_entry() {
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    let bytes = |entries: usize| libc::c_int::try_from(entries * entry).expect("a small listing");
    assert_eq!(listed_descriptor_count(-1, 16), None, "a failed call");
    assert_eq!(listed_descriptor_count(0, 16), None, "an empty listing");
    assert_eq!(
        listed_descriptor_count(bytes(16), 16),
        None,
        "a full, maybe truncated listing"
    );
    assert_eq!(listed_descriptor_count(bytes(15), 16), Some(15));
    assert_eq!(listed_descriptor_count(bytes(1), 16), Some(1));
}

#[cfg(target_os = "macos")]
#[test]
fn sealing_work_follows_the_open_descriptors_not_the_open_file_limit() -> io::Result<()> {
    let _forking = forking();
    raise_open_file_limit();
    let open = open_descriptor_count()?;
    let report = seal_in_forked_child([0, 1, 2], inherited_descriptor_bound()?)?;
    assert!(
        report.bound >= 65_536,
        "the open-file limit was raised far enough to measure: bound {}",
        report.bound
    );
    // The spawn itself opens a few descriptors in the child (Rust's exec-error pipe, stdio).
    let allowance = i64::try_from(open + 8).expect("a small descriptor count");
    assert!(
        report.visits <= allowance,
        "sealing visited {} descriptor numbers with {open} open and a bound of {}",
        report.visits,
        report.bound
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_full_listing_falls_back_to_sealing_every_number_below_the_bound() -> io::Result<()> {
    let _forking = forking();
    raise_open_file_limit();
    let source = std::fs::File::open("/dev/null")?;
    // Enough inheritable descriptors that the child's listing fills its array and is distrusted.
    let mut filler = Vec::with_capacity(LISTED_DESCRIPTOR_CAPACITY);
    for _ in 0..LISTED_DESCRIPTOR_CAPACITY {
        // SAFETY: F_DUPFD duplicates a live owned descriptor onto the lowest free number >= 3,
        // without close-on-exec; the result is owned below.
        let raw = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD, 3) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful duplication returned a new, unowned descriptor.
        filler.push(unsafe { OwnedFd::from_raw_fd(raw) });
    }
    let first = filler.first().expect("filler descriptors").as_raw_fd();
    let last = filler.last().expect("filler descriptors").as_raw_fd();
    assert!(
        last < ABOVE_CAPACITY,
        "the filler stays below {ABOVE_CAPACITY}: {last}"
    );
    // Past the listing's truncation point, so only the full walk reaches it.
    let above = inheritable_at(&source, ABOVE_CAPACITY)?;
    let probes = [first, last, above.as_raw_fd()];
    // A small explicit bound keeps the full walk to a few thousand numbers.
    let bound = ABOVE_CAPACITY + 1;
    let report = seal_in_forked_child(probes, bound)?;
    assert_probes_sealed(probes, &report);
    assert_eq!(
        report.visits,
        i64::from(bound - 3),
        "the fallback visits every number from 3 below bound {}",
        report.bound
    );
    let walked: Vec<i64> = (3..).take(VISIT_RECORD).collect();
    assert_eq!(
        report.visited, walked,
        "the fallback walks the numbers in order"
    );
    Ok(())
}
