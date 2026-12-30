//! How many password verifications run at once, against Python's database executor.
//!
//! Login and `keys/bootstrap` both run `AuthService.verify_password` through
//! `HTTPServer.run_db` (`src/gobby/servers/routes/auth.py:145`,
//! `src/gobby/servers/routes/api_keys.py:127`), which hands it to the bounded
//! `DatabaseExecutor` (`src/gobby/servers/http.py:587-589`, `src/gobby/app_context.py:173-177`).
//! That executor has `database_concurrency.executor_max_workers` threads
//! (`src/gobby/runner_init/storage.py:104-111`): at most that many verifications run at once,
//! and the rest wait in its queue. None is refused.

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::Poll;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::database_concurrency::pool_budget::{PoolBudget, StoredKeys, resolve_pool_budget};
use gobby_core::database_concurrency::{MIN_EXECUTOR_WORKERS, PostgresCapacity};
use gobby_core::family::lifecycle::start_families;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use tokio::sync::Semaphore;

use crate::auth_family::AuthFamily;
use crate::auth_family::body::PyStr;
use crate::auth_family::limiter::SystemClock;
use crate::auth_family::login::{verification_permits, verify_password};
use crate::auth_family::password::{DIGEST_LEN, PasswordKdf};
use crate::family_start::{FAMILY_STOP_BUDGET, fold_outcome};
use crate::front_door::auth::AuthState;
use crate::front_door::health::BackendState;
use crate::front_door::registry::activation_plan;
use crate::front_door::routes::RouteTable;
use crate::front_door::{FrontDoor, FrontDoorState};
use crate::native_pools::PoolOutcome;

/// An email `normalize_user_email` refuses (`src/gobby/identity.py:40-47`), so every
/// verification derives against the dummy hash without a user lookup.
const MALFORMED_EMAIL: &str = "not-an-email";
/// A hub nothing listens on. No verification here reaches it.
const UNREACHABLE_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test";
/// Bounds only a hang: no outcome depends on it.
const HANG_LIMIT: Duration = Duration::from_secs(60);

type Verification = Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send>>;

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

    fn in_flight(&self) -> usize {
        self.gate.lock().expect("the gate").in_flight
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
async fn poll_each_once(calls: &mut [Verification]) -> Vec<Poll<anyhow::Result<bool>>> {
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
    first_polls: Vec<Poll<anyhow::Result<bool>>>,
) -> Vec<Result<bool, String>> {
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

/// The budget a stored `executor_max_workers` of 11 resolves to.
fn eleven_workers() -> PoolBudget {
    let stored = StoredKeys {
        executor_max_workers: Some("11".to_owned()),
        ..StoredKeys::default()
    };
    let capacity = PostgresCapacity {
        max_connections: 100,
        superuser_reserved_connections: 3,
        reserved_connections: 0,
    };
    resolve_pool_budget(&stored, &capacity, 8).expect("11 workers fit the pool")
}

/// The permits number the executor's threads: a stored `executor_max_workers` of 11, which
/// Python's `DatabaseExecutor(max_workers=...)` takes as resolved
/// (`src/gobby/runner_init/storage.py:104-111`), gives 11 permits.
#[test]
fn permits_number_the_resolved_executor_workers() {
    let budget = eleven_workers();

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
                verify_password(Some(&pool), &permits, &kdf, &email, &password)
                    .await
                    .map(|verified| verified.is_some())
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
        vec![Ok(false); calls_made],
        "every call completes, none refused"
    );
}

/// The gated derivation a family owns while the test watches it.
#[derive(Clone)]
struct SharedKdf(Arc<GatedKdf>);

impl PasswordKdf for SharedKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        self.0.derive(password, salt)
    }
}

/// How many of `calls` logins a family started from `outcome` derives at once, and each
/// login's status.
fn derived_at_once(
    outcome: Option<PoolOutcome>,
    bound: usize,
    calls: usize,
) -> (usize, Vec<StatusCode>) {
    // One thread beyond the bound, so a derivation past it runs rather than waits for a thread.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(bound + 1)
        .build()
        .expect("a runtime");
    let kdf = Arc::new(GatedKdf::new(bound));
    let _open_at_end = OpenOnDrop(Arc::clone(&kdf));
    let home = tempfile::tempdir().expect("a Gobby home");
    let bootstrap = home.path().join("bootstrap.yaml");
    std::fs::write(&bootstrap, "daemon_port: 60887\nbind_host: 127.0.0.1\n")
        .expect("write the bootstrap file");

    runtime.block_on(async {
        let serve_pool = outcome.is_some().then(|| {
            let settings = PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-auth-verification-test".into(),
                acquire_timeout: Duration::from_secs(5),
            };
            Arc::new(Pool::build(UNREACHABLE_HUB, settings).expect("a lazy pool"))
        });
        let start = fold_outcome(outcome).expect("a start that is not refused");
        let degraded = DegradedServices::default();
        if let Some(name) = start.degraded {
            degraded.mark(name);
        }
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: start.budget,
            serve_pool,
            config,
            home: home.path().to_path_buf(),
            degraded,
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        let family: &'static dyn RouteFamily<FrontDoorState> = Box::leak(Box::new(
            AuthFamily::with(SharedKdf(Arc::clone(&kdf)), SystemClock),
        ));
        let routes = BTreeMap::from([("auth".to_owned(), RouteBackend::Native)]);
        start_families(
            &activation_plan(&[family], &routes),
            &context,
            FAMILY_STOP_BUDGET,
        )
        .await
        .expect("the family starts");

        let nothing_listens = SocketAddr::from(([127, 0, 0, 1], 9));
        let auth =
            AuthState::new("front-door-secret".to_owned(), None, bootstrap).expect("auth state");
        let mut state = FrontDoorState::new(nothing_listens, BackendState::Down, Arc::new(auth));
        state.context = Arc::new(context);
        let table = RouteTable::new(&[family], &routes, &state);
        let door = Arc::new(FrontDoor::new(state, table));
        let logins: Vec<_> = (0..calls)
            .map(|_| {
                let door = Arc::clone(&door);
                let request = Request::post("/api/auth/login")
                    .header("host", "127.0.0.1:60887")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"email":"{MALFORMED_EMAIL}","password":"a password"}}"#
                    )))
                    .expect("a login");
                tokio::spawn(async move {
                    let peer = SocketAddr::from(([127, 0, 0, 1], 4100));
                    door.handle(request, peer, false).await.status()
                })
            })
            .collect();

        let full_or_done = async {
            while kdf.in_flight() < bound && !logins.iter().all(|login| login.is_finished()) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        // Too few derivations never fill the bound: then the peak below says how many ran.
        let _ = tokio::time::timeout(HANG_LIMIT, full_or_done).await;
        // The spare thread takes blocking work in order, so a derivation past the bound has
        // started, and counted itself, before this work queued behind it runs.
        for _ in 0..calls {
            tokio::task::yield_now().await;
            tokio::task::spawn_blocking(|| ()).await.expect("a thread");
        }
        kdf.open_when(true);

        let mut statuses = Vec::new();
        for login in logins {
            statuses.push(login.await.expect("a login answers"));
        }
        (kdf.peak(), statuses)
    })
}

/// The family derives as many passwords at once as the start's budget gives the executor
/// threads. Python has no start without that number: `init_runtime_capacity` resolves it or
/// fails (`src/gobby/runner_init/storage.py:99-112`). A gdaemon whose budget read failed, or with
/// no hub database, still answers login, and there the least the resolver accepts is the bound.
#[test]
fn the_family_bounds_verifications_by_the_start_it_had() {
    let least = MIN_EXECUTOR_WORKERS as usize;
    let observed = [
        (
            "a resolved budget",
            Some(PoolOutcome::Ready(eleven_workers())),
            11,
        ),
        (
            "a failed budget read",
            Some(PoolOutcome::Degraded {
                reason: "database_pool",
            }),
            least,
        ),
        ("no hub database", None, least),
    ]
    .map(|(start, outcome, bound)| (start, derived_at_once(outcome, bound, 2 * bound)));

    let answered = |bound: usize| (bound, vec![StatusCode::UNAUTHORIZED; 2 * bound]);
    assert_eq!(
        observed,
        [
            ("a resolved budget", answered(11)),
            ("a failed budget read", answered(least)),
            ("no hub database", answered(least)),
        ]
    );
}
