//! The unit tests' one process logger.
//!
//! The `log` crate admits one logger per process, and `cargo test` runs a
//! crate's unit tests as threads of one process. This logger is installed once
//! for every module, and it hands each record to the capture running on the
//! thread that logged it, so a test sees only its own records whether its
//! runner gives it a process or a thread. A record logged outside any capture,
//! or on a thread the captured code spawned, is dropped.

use std::cell::RefCell;
use std::sync::Once;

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

struct ThreadLogger;

static LOGGER: ThreadLogger = ThreadLogger;
static INSTALL: Once = Once::new();

impl log::Log for ThreadLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        ACTIVE
            .try_with(|active| active.borrow().is_some())
            .unwrap_or(false)
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // Formatted before the buffer is borrowed, so an argument that logs
        // while it is formatted cannot borrow it twice.
        let captured = Captured {
            level: record.level(),
            target: record.target().to_string(),
            message: record.args().to_string(),
        };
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
    INSTALL.call_once(|| {
        log::set_logger(&LOGGER).expect("the test logger is the only logger this process installs");
        log::set_max_level(log::LevelFilter::Trace);
    });
    let scope = Scope::open();
    let result = f();
    (result, scope.close())
}

mod tests {
    use super::{Captured, capture};
    use std::sync::Barrier;

    fn warn(message: &str) -> Captured {
        Captured {
            level: log::Level::Warn,
            target: module_path!().to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn capture_keeps_each_threads_records_while_captures_overlap() {
        let inside = Barrier::new(2);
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
}
