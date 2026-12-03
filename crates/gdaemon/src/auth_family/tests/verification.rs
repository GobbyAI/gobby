//! How many password verifications run at once, against Python's database executor.
//!
//! Login and `keys/bootstrap` both run `AuthService.verify_password` through
//! `HTTPServer.run_db` (`src/gobby/servers/routes/auth.py:145`,
//! `src/gobby/servers/routes/api_keys.py:127`), which hands it to the bounded
//! `DatabaseExecutor` (`src/gobby/servers/http.py:587-589`, `src/gobby/app_context.py:173-177`).
//! That executor has `database_concurrency.executor_max_workers` threads
//! (`src/gobby/runner_init/storage.py:104-111`): at most that many verifications run at once,
//! and the rest wait in its queue. None is refused.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::Poll;
use std::time::Duration;

use gobby_core::database_concurrency::pool_budget::{StoredKeys, resolve_pool_budget};
use gobby_core::database_concurrency::{MIN_EXECUTOR_WORKERS, PostgresCapacity};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use tokio::sync::Semaphore;

use crate::auth_family::body::PyStr;
use crate::auth_family::login::{verification_permits, verify_password};
use crate::auth_family::password::{DIGEST_LEN, PasswordKdf};

/// An email `normalize_user_email` refuses (`src/gobby/identity.py:40-47`), so every
/// verification derives against the dummy hash without a user lookup.
const MALFORMED_EMAIL: &str = "not-an-email";
/// A hub nothing listens on. No verification here reaches it.
const UNREACHABLE_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test";
/// Bounds only a hang: no outcome depends on it.
const HANG_LIMIT: Duration = Duration::from_secs(60);

type Verification = Pin<Box<dyn Future<Output = anyhow::Result<Option<String>>> + Send>>;

#[derive(Default)]
struct Gate {
    in_flight: usize,
    peak: usize,
    open: bool,
}

/// A derivation that holds every caller until its gate opens and counts how many are inside
/// at once. It opens the gate itself once more than `bound` are inside, which is already the
/// overshoot the test looks for.
struct GatedKdf {
    bound: usize,
    gate: Mutex<Gate>,
    opened: Condvar,
}

impl GatedKdf {
    fn new(bound: usize) -> Self {
        Self {
            bound,
            gate: Mutex::new(Gate::default()),
            opened: Condvar::new(),
        }
    }

    /// Opens the gate when `ready`; otherwise leaves it as it is.
    fn open_when(&self, ready: bool) {
        let mut gate = self.gate.lock().expect("the gate");
        gate.open |= ready;
        self.opened.notify_all();
    }

    fn peak(&self) -> usize {
        self.gate.lock().expect("the gate").peak
    }
}

impl PasswordKdf for GatedKdf {
    fn derive(&self, _password: &[u8], _salt: &[u8]) -> [u8; DIGEST_LEN] {
        let mut gate = self.gate.lock().expect("the gate");
        gate.in_flight += 1;
        gate.peak = gate.peak.max(gate.in_flight);
        gate.open |= gate.in_flight > self.bound;
        self.opened.notify_all();
        let mut gate = self
            .opened
            .wait_while(gate, |gate| !gate.open)
            .expect("the gate");
        gate.in_flight -= 1;
        [0; DIGEST_LEN]
    }
}

/// Opens the gate however the test ends, so no held derivation outlives it.
struct OpenOnDrop(Arc<GatedKdf>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open_when(true);
    }
}

/// Polls every call once, so each one either starts its derivation or waits for a permit.
async fn poll_each_once(calls: &mut [Verification]) -> Vec<Poll<anyhow::Result<Option<String>>>> {
    poll_fn(|context| {
        Poll::Ready(
            calls
                .iter_mut()
                .map(|call| call.as_mut().poll(context))
                .collect(),
        )
    })
    .await
}

/// Each call's result, rendered so a refusal shows its message.
async fn finish(
    calls: Vec<Verification>,
    first_polls: Vec<Poll<anyhow::Result<Option<String>>>>,
) -> Vec<Result<Option<String>, String>> {
    let mut results = Vec::new();
    for (call, first_poll) in calls.into_iter().zip(first_polls) {
        let result = match first_poll {
            Poll::Ready(result) => result,
            Poll::Pending => call.await,
        };
        results.push(result.map_err(|error| error.to_string()));
    }
    results
}

/// The permits number the executor's threads: a stored `executor_max_workers` of 11, which
/// Python's `DatabaseExecutor(max_workers=...)` takes as resolved
/// (`src/gobby/runner_init/storage.py:104-111`), gives 11 permits.
#[test]
fn permits_number_the_resolved_executor_workers() {
    let stored = StoredKeys {
        executor_max_workers: Some("11".to_owned()),
        ..StoredKeys::default()
    };
    let capacity = PostgresCapacity {
        max_connections: 100,
        superuser_reserved_connections: 3,
        reserved_connections: 0,
    };
    let budget = resolve_pool_budget(&stored, &capacity, 8).expect("11 workers fit the pool");

    let permits = verification_permits(&budget);

    assert_eq!(budget.resolution.executor_max_workers, 11);
    assert_eq!(permits.available_permits(), 11);
}

#[tokio::test]
async fn verifications_beyond_the_executor_size_queue_and_never_exceed_it() {
    let bound = MIN_EXECUTOR_WORKERS as usize;
    let calls_made = 2 * bound;
    let permits = Arc::new(Semaphore::new(bound));
    let kdf = Arc::new(GatedKdf::new(bound));
    let _open_at_end = OpenOnDrop(Arc::clone(&kdf));
    let pool = Arc::new(
        Pool::build(
            UNREACHABLE_HUB,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-auth-verification-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a lazy pool"),
    );
    let mut calls: Vec<Verification> = (0..calls_made)
        .map(|_| {
            let (pool, permits, kdf) = (Arc::clone(&pool), Arc::clone(&permits), Arc::clone(&kdf));
            Box::pin(async move {
                let email = PyStr::from_text(MALFORMED_EMAIL.to_owned());
                let password = PyStr::from_text("a password".to_owned());
                verify_password(Some(&pool), &permits, &kdf, &email, &password).await
            }) as Verification
        })
        .collect();

    let first_polls = poll_each_once(&mut calls).await;
    // Every permit taken means the calls past the bound are waiting for one, not deriving.
    kdf.open_when(permits.available_permits() == 0);
    let results = tokio::time::timeout(HANG_LIMIT, finish(calls, first_polls))
        .await
        .expect("every verification completes");

    assert!(
        kdf.peak() <= bound,
        "{} verifications derived at once; the executor runs at most {bound}",
        kdf.peak()
    );
    assert_eq!(
        results,
        vec![Ok(None); calls_made],
        "every call completes, none refused"
    );
}
