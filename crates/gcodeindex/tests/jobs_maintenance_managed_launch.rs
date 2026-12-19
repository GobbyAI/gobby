//! The grant-issuing launch (#26937, static H1) over a recording issuer on a real tokio
//! runtime. The production issuer, gruntime's `MaintenanceGrantIssuer`, is a pass-through
//! behind the same seam, and its database behaviour (a binding per project, revocation, the
//! 42501 refusal) is witnessed in gruntime/tests/maintenance_grant.rs.
//!
//! - `open` issues for exactly the project it is given, with the caller's timeout as the
//!   deadline, and the lease carries that execution's environment.
//! - An explicit release, and separately a dropped lease, revoke that same execution once.
//! - An issue or revoke failure comes back without hub material.
//! - Every call works from the job's own std thread and from a thread inside the runtime's
//!   context, with no nested-runtime panic.

use std::ffi::OsString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gobby_codeindex::jobs::maintenance::MaintenanceLaunch;
use gobby_codeindex::jobs::maintenance_launch::{MaintenanceIssuer, ManagedMaintenanceLaunch};
use gobby_core::child::ProviderEnvironment;
use tokio::runtime::{Builder, Handle};
use tokio::sync::{Semaphore, oneshot};

const TARGET: &str = "c9e3a2f4-6d5b-4a7c-9e8f-3b4a5f6e7d8c";
const TIMEOUT: Duration = Duration::from_secs(600);
/// Hub material an issuer error may carry; no launch error may show it.
const SECRET: &str = "postgresql://gobby_mnt_x:launch-secret@hub/gobby";

#[derive(Default)]
struct Recorder {
    log: Mutex<Vec<String>>,
    next: AtomicUsize,
    fail_open: bool,
    fail_revoke: bool,
    /// An issue waits here for a permit.
    hold: Option<Semaphore>,
}

impl Recorder {
    fn events(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

struct Issued {
    id: usize,
    project: String,
}

impl MaintenanceIssuer for Recorder {
    type Issued = Issued;
    type Error = String;

    async fn open(&self, project_id: &str, deadline: Duration) -> Result<Issued, String> {
        // A real await point: the launch must drive the future on the runtime.
        tokio::task::yield_now().await;
        if let Some(hold) = &self.hold {
            hold.acquire().await.expect("the hold stays open").forget();
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("open {project_id} {deadline:?}"));
        if self.fail_open {
            return Err(format!("issue refused by {SECRET}"));
        }
        Ok(Issued {
            id: self.next.fetch_add(1, Ordering::SeqCst) + 1,
            project: project_id.to_string(),
        })
    }

    fn env(issued: &Issued) -> ProviderEnvironment {
        ProviderEnvironment::from([
            (
                OsString::from("GOBBY_GRANT"),
                OsString::from(format!("grant-{}", issued.id)),
            ),
            (
                OsString::from("GOBBY_PROJECT"),
                OsString::from(&issued.project),
            ),
        ])
    }

    async fn revoke(&self, issued: Issued) -> Result<(), String> {
        tokio::task::yield_now().await;
        self.log
            .lock()
            .unwrap()
            .push(format!("revoke {}", issued.id));
        if self.fail_revoke {
            return Err(format!("revoke refused by {SECRET}"));
        }
        Ok(())
    }
}

/// A current-thread runtime driven by its own thread until the value drops, as the daemon's
/// runtime runs beside the job threads.
struct Runtime {
    handle: Handle,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Runtime {
    fn start() -> Self {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let handle = runtime.handle().clone();
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            runtime.block_on(async {
                let _ = stopped.await;
            });
        });
        Self {
            handle,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn launch(runtime: &Runtime, issuer: &Arc<Recorder>) -> ManagedMaintenanceLaunch<Recorder> {
    ManagedMaintenanceLaunch::new(runtime.handle.clone(), Arc::clone(issuer))
}

fn issued_env(id: usize) -> ProviderEnvironment {
    Recorder::env(&Issued {
        id,
        project: TARGET.to_string(),
    })
}

fn assert_no_material(text: &str) {
    assert!(!text.is_empty(), "the failure says something");
    assert!(!text.contains(SECRET), "hub material in {text:?}");
    assert!(!text.contains("launch-secret"), "a password in {text:?}");
    assert!(
        !text.contains("postgresql://"),
        "a connection string in {text:?}"
    );
}

#[test]
fn managed_open_issues_for_the_project_and_the_lease_carries_its_env() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder::default());
    let lease = launch(&runtime, &issuer)
        .open(TARGET, TIMEOUT)
        .expect("an admitted project opens");
    assert_eq!(
        issuer.events(),
        vec![format!("open {TARGET} {TIMEOUT:?}")],
        "one issue, for exactly the project, with the caller's timeout as its deadline"
    );
    assert_eq!(
        lease.env(),
        &issued_env(1),
        "the lease carries the issued execution's environment"
    );
    lease.release().expect("release");
}

#[test]
fn managed_release_revokes_the_same_grant_once() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder::default());
    let lease = launch(&runtime, &issuer)
        .open(TARGET, TIMEOUT)
        .expect("open");
    lease.release().expect("an explicit release revokes");
    assert_eq!(
        issuer.events(),
        vec![format!("open {TARGET} {TIMEOUT:?}"), "revoke 1".to_string()],
        "release revokes the execution it opened, once"
    );
}

#[test]
fn managed_drop_revokes_the_same_grant_once() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder::default());
    let lease = launch(&runtime, &issuer)
        .open(TARGET, TIMEOUT)
        .expect("open");
    drop(lease);
    assert_eq!(
        issuer.events(),
        vec![format!("open {TARGET} {TIMEOUT:?}"), "revoke 1".to_string()],
        "a dropped lease revokes the execution it opened, once"
    );
}

#[test]
fn managed_issue_failure_is_redacted_and_revokes_nothing() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder {
        fail_open: true,
        ..Recorder::default()
    });
    let error = launch(&runtime, &issuer)
        .open(TARGET, TIMEOUT)
        .expect_err("a refused issue is an error");
    assert_no_material(&error);
    assert!(
        !error.contains("not wired"),
        "the error is the issue failure, redacted: {error:?}"
    );
    assert_eq!(
        issuer.events(),
        vec![format!("open {TARGET} {TIMEOUT:?}")],
        "nothing was issued, so nothing is revoked"
    );
}

/// An issue that outlives its caller's wait has no lease, so the launch revokes it itself.
#[test]
fn managed_issue_that_outlives_its_wait_is_revoked() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder {
        hold: Some(Semaphore::new(0)),
        ..Recorder::default()
    });
    let wait = Duration::from_millis(1);
    let error = launch(&runtime, &issuer)
        .open(TARGET, wait)
        .expect_err("the wait ends before the issue");
    assert_no_material(&error);
    assert_eq!(issuer.events(), Vec::<String>::new(), "nothing issued yet");

    issuer.hold.as_ref().expect("held").add_permits(1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while issuer.events().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        issuer.events(),
        vec![format!("open {TARGET} {wait:?}"), "revoke 1".to_string()],
        "the late issue is revoked, once"
    );
}

#[test]
fn managed_revoke_failure_is_reported_without_material() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder {
        fail_revoke: true,
        ..Recorder::default()
    });
    let lease = launch(&runtime, &issuer)
        .open(TARGET, TIMEOUT)
        .expect("open");
    let error = lease
        .release()
        .expect_err("a refused revoke is reported by release");
    assert_no_material(&error);
    assert_eq!(
        issuer.events(),
        vec![format!("open {TARGET} {TIMEOUT:?}"), "revoke 1".to_string()],
        "the revoke was attempted once"
    );
}

struct Captured(Mutex<Vec<String>>);

impl log::Log for Captured {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        self.0.lock().unwrap().push(record.args().to_string());
    }

    fn flush(&self) {}
}

/// The drop path has no caller to tell, so it logs, naming the project and nothing else.
#[test]
fn managed_drop_revoke_failure_is_logged_without_material() {
    const DROPPED: &str = "d1f4b3a5-7e6c-4b8d-8f9a-4c5b6a7f8e9d";
    static LOG: Captured = Captured(Mutex::new(Vec::new()));
    log::set_logger(&LOG).expect("the only logger of this binary");
    log::set_max_level(log::LevelFilter::Trace);
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder {
        fail_revoke: true,
        ..Recorder::default()
    });
    let lease = launch(&runtime, &issuer)
        .open(DROPPED, TIMEOUT)
        .expect("open");
    drop(lease);
    assert_eq!(
        issuer.events(),
        vec![
            format!("open {DROPPED} {TIMEOUT:?}"),
            "revoke 1".to_string()
        ],
        "the revoke was attempted once"
    );
    let logged = LOG.0.lock().unwrap().clone();
    let about_it: Vec<_> = logged
        .iter()
        .filter(|line| line.contains(DROPPED))
        .collect();
    assert_eq!(about_it.len(), 1, "one line for the project: {logged:?}");
    for line in &logged {
        assert_no_material(line);
        assert!(!line.contains("grant-1"), "grant material in {line:?}");
    }
}

#[test]
fn managed_calls_from_inside_the_runtime_context_do_not_panic() {
    let runtime = Runtime::start();
    let issuer = Arc::new(Recorder::default());
    let managed = Arc::new(launch(&runtime, &issuer));
    let inside = Arc::clone(&managed);
    let joined = std::thread::spawn({
        let handle = runtime.handle.clone();
        move || {
            handle.block_on(async move {
                handle_spawn_blocking(move || {
                    let released = inside.open(TARGET, TIMEOUT).expect("open in context");
                    released.release().expect("release in context");
                    let dropped = inside.open(TARGET, TIMEOUT).expect("open in context");
                    drop(dropped);
                })
                .await
            })
        }
    })
    .join();
    assert!(joined.is_ok(), "the driver thread did not panic");
    assert_eq!(
        joined.unwrap(),
        Ok(()),
        "open, release and drop inside the runtime's context run without a nested-runtime panic"
    );
    assert_eq!(
        issuer.events(),
        vec![
            format!("open {TARGET} {TIMEOUT:?}"),
            "revoke 1".to_string(),
            format!("open {TARGET} {TIMEOUT:?}"),
            "revoke 2".to_string(),
        ],
        "each lease revokes its own execution once"
    );
}

/// Runs `work` on the runtime's blocking pool, whose threads are inside its context, and
/// reports whether it panicked.
async fn handle_spawn_blocking(work: impl FnOnce() + Send + 'static) -> Result<(), String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("blocking work failed: {error}"))
}
