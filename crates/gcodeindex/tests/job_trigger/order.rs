use std::cell::Cell;
use std::time::{Duration, Instant};

use gobby_core::periodic::NativeFuture;
use tokio::runtime::Runtime;

use super::wait_for_barrier;

pub(super) struct EditLockKeys {
    pub(super) first_project: i64,
    pub(super) first_file: i64,
    pub(super) second_project: i64,
    pub(super) second_file: i64,
    pub(super) fence: i64,
}

#[derive(Clone, Copy, Debug, Default)]
struct ObservedTimes {
    first_release: Option<Duration>,
    second_lock: Option<Duration>,
    second_publish: Option<Duration>,
}

pub(super) fn wait_for_independent_root(
    rt: &Runtime,
    run: &mut NativeFuture,
    mut snapshot: impl FnMut() -> (bool, bool, bool),
    release_second_file: impl FnOnce(),
    notify: impl FnOnce(),
    diagnostic: impl Fn(&str, bool) -> String,
) {
    let start = Instant::now();
    notify();
    let times = Cell::new(ObservedTimes::default());
    let mut observe = || {
        let (first, second, published) = snapshot();
        let elapsed = start.elapsed();
        let mut observed = times.get();
        if !first {
            observed.first_release.get_or_insert(elapsed);
        }
        if second {
            observed.second_lock.get_or_insert(elapsed);
        }
        if published {
            observed.second_publish.get_or_insert(elapsed);
        }
        times.set(observed);
        (first, second, published)
    };
    let report = |phase, returned| {
        format!(
            "{}; observed since second notify: {:?}",
            diagnostic(phase, returned),
            times.get()
        )
    };

    // The first batch can yield and retry under a different backend. Only the
    // original worker counts. Keep the second file held so a brief second run
    // cannot finish between samples before we see its project lock.
    let mut overlap = false;
    let mut returned = wait_for_barrier(
        rt,
        run,
        Duration::from_secs(5),
        || {
            let (first, second, _) = observe();
            overlap = first && second;
            overlap || !first
        },
        |returned| {
            report(
                "overlapping original first and second project locks",
                returned,
            )
        },
    );
    if !overlap && !returned && times.get().second_lock.is_none() {
        // The verdict is already a failure. Leave the file held and keep
        // observing long enough to report a late second start if it occurs.
        returned = wait_for_barrier(
            rt,
            run,
            Duration::from_secs(10),
            || {
                observe();
                times.get().second_lock.is_some()
            },
            |returned| {
                report(
                    "original first worker did not overlap second worker (no late start observed)",
                    returned,
                )
            },
        );
    }
    assert!(
        overlap && !returned,
        "{}",
        report(
            "original first worker did not overlap second worker",
            returned,
        )
    );
    release_second_file();

    let returned = wait_for_barrier(
        rt,
        run,
        Duration::from_secs(30),
        || observe().2,
        |returned| report("second root publishing its selector", returned),
    );
    assert!(
        !returned,
        "{}",
        report(
            "edit driver returned before the first file was unlocked",
            returned,
        )
    );
}
