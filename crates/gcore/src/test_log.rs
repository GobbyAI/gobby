//! The unit tests' one process logger, and a bounded meeting point for the
//! tests that overlap threads.
//!
//! The `log` crate admits one logger per process, and `cargo test` runs a
//! crate's unit tests as threads of one process. This logger is installed once
//! for every module. It hands each record to the capture running on the thread
//! that logged it, so a test sees only its own records whether its runner gives
//! it a process or a thread. It also hands every record to each process-wide
//! capture that is open, whichever thread logged it. A record logged outside any
//! capture is dropped, as is one logged on a thread the captured code spawned
//! while only a per-thread capture is open.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::time::Duration;

/// One record logged inside a capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Captured {
    pub(crate) level: log::Level,
    pub(crate) target: String,
    pub(crate) message: String,
}

impl Captured {
    /// The record as `LEVEL: message`.
    pub(crate) fn line(&self) -> String {
        format!("{}: {}", self.level, self.message)
    }
}

thread_local! {
    /// The records of the capture running on this thread, if one is.
    static ACTIVE: RefCell<Option<Vec<Captured>>> = const { RefCell::new(None) };
}

/// The open process-wide captures, each with its records so far.
static PROCESS: Mutex<Vec<(u64, Vec<Captured>)>> = Mutex::new(Vec::new());
static NEXT_PROCESS: AtomicU64 = AtomicU64::new(0);

fn process_captures() -> MutexGuard<'static, Vec<(u64, Vec<Captured>)>> {
    PROCESS.lock().unwrap_or_else(PoisonError::into_inner)
}

struct ThreadLogger;

static LOGGER: ThreadLogger = ThreadLogger;
static INSTALL: Once = Once::new();

fn install() {
    INSTALL.call_once(|| {
        log::set_logger(&LOGGER).expect("the test logger is the only logger this process installs");
        log::set_max_level(log::LevelFilter::Trace);
    });
}

fn thread_capturing() -> bool {
    ACTIVE
        .try_with(|active| active.borrow().is_some())
        .unwrap_or(false)
}

impl log::Log for ThreadLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        thread_capturing() || !process_captures().is_empty()
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // Formatted before any buffer is borrowed or locked, so an argument that
        // logs while it is formatted cannot borrow or lock one twice.
        let captured = Captured {
            level: record.level(),
            target: record.target().to_string(),
            message: record.args().to_string(),
        };
        for (_, records) in process_captures().iter_mut() {
            records.push(captured.clone());
        }
        let _ = ACTIVE.try_with(|active| {
            if let Some(records) = active.borrow_mut().as_mut() {
                records.push(captured);
            }
        });
    }

    fn flush(&self) {}
}

/// Ends a capture and restores the one it shadowed, also when `f` panics.
struct Scope {
    shadowed: Option<Option<Vec<Captured>>>,
}

impl Scope {
    fn open() -> Self {
        Self {
            shadowed: Some(ACTIVE.with(|active| active.replace(Some(Vec::new())))),
        }
    }

    fn close(mut self) -> Vec<Captured> {
        self.restore().unwrap_or_default()
    }

    fn restore(&mut self) -> Option<Vec<Captured>> {
        let shadowed = self.shadowed.take()?;
        ACTIVE.with(|active| active.replace(shadowed))
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Runs `f` and returns every record this thread logged while it ran, at any
/// level and target. A capture nested inside another keeps its records from
/// the outer one.
pub(crate) fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<Captured>) {
    install();
    let scope = Scope::open();
    let result = f();
    (result, scope.close())
}

/// Ends a process-wide capture, also when `f` panics.
struct ProcessScope {
    id: Option<u64>,
}

impl ProcessScope {
    fn open() -> Self {
        let id = NEXT_PROCESS.fetch_add(1, Ordering::Relaxed);
        process_captures().push((id, Vec::new()));
        Self { id: Some(id) }
    }

    fn close(mut self) -> Vec<Captured> {
        self.remove().unwrap_or_default()
    }

    fn remove(&mut self) -> Option<Vec<Captured>> {
        let id = self.id.take()?;
        let mut open = process_captures();
        let position = open.iter().position(|(open_id, _)| *open_id == id)?;
        Some(open.remove(position).1)
    }
}

impl Drop for ProcessScope {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Runs `f` and returns every record any thread of this process logged while
/// it ran, at any level and target. Under a runner that runs tests as threads
/// it also takes the records of tests running beside it, so it suits checks
/// that a record is absent, not checks that one is present.
pub(crate) fn capture_process<R>(f: impl FnOnce() -> R) -> (R, Vec<Captured>) {
    install();
    let scope = ProcessScope::open();
    let result = f();
    (result, scope.close())
}

/// A meeting point for `parties` threads. A thread whose partners do not all
/// arrive within `timeout` panics instead of waiting on, so a partner that
/// panicked fails the test rather than hanging it.
pub(crate) struct Rendezvous {
    parties: usize,
    timeout: Duration,
    arrivals: Mutex<Arrivals>,
    met: Condvar,
}

#[derive(Default)]
struct Arrivals {
    waiting: usize,
    round: u64,
}

impl Rendezvous {
    pub(crate) fn new(parties: usize, timeout: Duration) -> Self {
        Self {
            parties,
            timeout,
            arrivals: Mutex::new(Arrivals::default()),
            met: Condvar::new(),
        }
    }

    /// Returns once every party has arrived at this meeting, or panics when
    /// `timeout` passes first.
    pub(crate) fn wait(&self) {
        let mut arrivals = self.arrivals.lock().unwrap_or_else(PoisonError::into_inner);
        let round = arrivals.round;
        arrivals.waiting += 1;
        if arrivals.waiting == self.parties {
            arrivals.waiting = 0;
            arrivals.round += 1;
            self.met.notify_all();
            return;
        }
        let (arrivals, wait) = self
            .met
            .wait_timeout_while(arrivals, self.timeout, |arrivals| arrivals.round == round)
            .unwrap_or_else(PoisonError::into_inner);
        drop(arrivals);
        assert!(
            !wait.timed_out(),
            "a partner did not arrive within {:?}",
            self.timeout
        );
    }
}

mod tests {
    use super::{Captured, Rendezvous, capture, capture_process};
    use std::time::Duration;

    const MEETING_TIMEOUT: Duration = Duration::from_secs(10);

    fn warn(message: &str) -> Captured {
        Captured {
            level: log::Level::Warn,
            target: module_path!().to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn capture_keeps_each_threads_records_while_captures_overlap() {
        let inside = Rendezvous::new(2, MEETING_TIMEOUT);
        let overlapped = |message: &'static str| {
            capture(|| {
                inside.wait();
                log::warn!("{message}");
                inside.wait();
            })
            .1
        };

        let observed = std::thread::scope(|scope| {
            let first = scope.spawn(|| overlapped("first thread"));
            let second = scope.spawn(|| overlapped("second thread"));
            [
                first.join().expect("first thread"),
                second.join().expect("second thread"),
            ]
        });
        assert_eq!(
            observed,
            [vec![warn("first thread")], vec![warn("second thread")]]
        );
    }

    #[test]
    fn capture_drops_records_logged_outside_it_and_keeps_every_level() {
        log::warn!("before the capture");
        let ((), records) = capture(|| {
            log::trace!("inside at trace");
            log::error!("inside at error");
        });
        log::warn!("after the capture");

        let lines: Vec<_> = records.iter().map(Captured::line).collect();
        assert_eq!(lines, ["TRACE: inside at trace", "ERROR: inside at error"]);
    }

    #[test]
    fn capture_nested_in_another_keeps_its_records_from_the_outer_one() {
        let ((inner, ()), outer) = capture(|| {
            log::warn!("outer before");
            let inner = capture(|| log::warn!("inner")).1;
            log::warn!("outer after");
            (inner, ())
        });

        assert_eq!(
            (inner, outer),
            (
                vec![warn("inner")],
                vec![warn("outer before"), warn("outer after")]
            )
        );
    }

    #[test]
    fn capture_that_panics_restores_the_capture_it_shadowed() {
        let ((), outer) = capture(|| {
            let inner = std::panic::catch_unwind(|| capture(|| panic!("fixture panic")));
            assert!(inner.is_err(), "the inner capture panicked");
            log::warn!("outer after the panic");
        });

        assert_eq!(outer, [warn("outer after the panic")]);
    }

    #[test]
    fn capture_process_takes_records_from_threads_the_captured_code_spawns() {
        let ((), records) = capture_process(|| {
            log::warn!("process capture on the calling thread");
            std::thread::spawn(|| log::warn!("process capture on a spawned thread"))
                .join()
                .expect("spawned thread");
        });

        let ours: Vec<_> = records
            .into_iter()
            .filter(|record| record.message.starts_with("process capture on "))
            .collect();
        assert_eq!(
            ours,
            [
                warn("process capture on the calling thread"),
                warn("process capture on a spawned thread"),
            ]
        );
    }

    #[test]
    fn rendezvous_waiter_panics_when_its_partner_never_arrives() {
        let timeout = Duration::from_millis(50);
        let lone = Rendezvous::new(2, timeout);

        let waited = std::panic::catch_unwind(|| lone.wait());

        let message = waited
            .expect_err("a lone waiter panics")
            .downcast::<String>()
            .map(|message| *message);
        assert_eq!(
            message.ok(),
            Some(format!("a partner did not arrive within {timeout:?}"))
        );
    }
}
