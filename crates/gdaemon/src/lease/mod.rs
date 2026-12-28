//! Database-wide singleton authority, independent of the live serve lifecycle.
//!
//! The lifecycle layer schedules `supervised_heartbeat` periodically. Every
//! operation is bounded; failure discards the dedicated session and its fence.
//! Fences must never be cached by consumers beyond the owner's live authority.

pub mod admin_api;
mod named_lock;
pub mod standby;

pub use named_lock::{NamedGuard, NamedLock};

use anyhow::{Result, bail};
use deadpool_postgres::{ClientWrapper, Transaction};
use futures_util::future::BoxFuture;
use gobby_core::bootstrap::DEFAULT_LEASE_HEARTBEAT_TIMEOUT;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use rand::RngCore;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

pub(crate) const NAMESPACE: &str = "gobby-single-active-daemon-v1";
pub(crate) const APPLICATION_PREFIX: &str = "gobby-lease-v1:";
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
/// A heartbeat answered later than this is logged: still held, but the lease's session is slow.
const SLOW_HEARTBEAT: Duration = Duration::from_secs(1);

/// Why every other acquisition is refused while a lease lifetime is open.
pub(crate) const LIFETIME_OPEN: &str = "this daemon's lease lifetime has not ended";

/// Node mode has no local hub authority, even if database credentials exist.
pub use gobby_core::bootstrap::RunMode as LeaseMode;

/// The lease state families read through their context is the one this authority publishes.
pub use gobby_core::family::LeaseState;

/// The epoch and signing secret rotate together at successful acquisition.
/// Intentionally has no Debug implementation: the signing secret is sensitive.
pub struct Fence {
    pub epoch: i64,
    pub signing_secret: String,
}

struct Authority {
    client: ClientWrapper,
    fence: Fence,
    /// Every write fence handed out for this acquisition is a clone, so one mark reaches all.
    write_fence: WriteFence,
    /// The lease session's server process and lock keys, which a lock check looks up.
    pid: i32,
    keys: (i32, i32),
}

/// Why [`ActiveDaemonLease::run_fenced`] did not return `f`'s value.
#[derive(Debug)]
pub enum FencedError<E> {
    /// The lease is not held, was published lost, or its session failed; the loss is published.
    Lost(anyhow::Error),
    /// `f` failed on a live session; its transaction was rolled back and the lease is still held.
    Inner(E),
}

/// Publishes the lease as lost without taking its lock, so a monitor that cannot reach the lease
/// still fails closed. Authority published as lost is never reused: the next acquisition
/// discards it and acquires afresh.
#[derive(Clone)]
pub struct LeaseLoss {
    state: watch::Sender<LeaseState>,
    /// The held authority's write fence, which a real loss marks.
    fence: Option<WriteFence>,
}

impl LeaseLoss {
    /// Publishes a deliberate end. Its last writes still pass the write fence, so it leaves the
    /// fence unmarked. Lost only ever replaces Active, so a publish after the release leaves
    /// Standby.
    pub fn publish(&self) {
        self.replace_active(|| {});
    }

    /// Publishes a lease that could no longer be verified, and marks its write fence before any
    /// watcher sees Lost. It marks nothing after a deliberate end.
    pub(crate) fn publish_unverified(&self) {
        self.replace_active(|| self.mark());
    }

    fn replace_active(&self, before: impl FnOnce()) {
        self.state.send_if_modified(|state| {
            let held = *state == LeaseState::Active;
            if held {
                before();
                *state = LeaseState::Lost;
            }
            held
        });
    }

    fn mark(&self) {
        if let Some(fence) = &self.fence {
            fence.mark_lost();
        }
    }

    /// A receiver of the lease watch with its current value marked seen.
    pub fn watch(&self) -> watch::Receiver<LeaseState> {
        self.state.subscribe()
    }
}

/// One lifetime of the services that run under this lease. While it is open, nothing else
/// acquires. Dropping it without passing it to the next `begin_lifetime` abandons it: that
/// lifetime never ends and acquisition stays refused for the rest of the process. A lifetime
/// ends only through the lease that issued it; another lease refuses it.
#[must_use = "a dropped lifetime is abandoned: acquisition stays refused in this process"]
pub struct LeaseLifetime {
    loss: LeaseLoss,
    ended: bool,
}

impl LeaseLifetime {
    /// Publishes Lost if the watch still reads Active.
    pub fn lose(&self) {
        self.loss.publish();
    }
}

impl Drop for LeaseLifetime {
    fn drop(&mut self) {
        if !self.ended {
            self.loss.publish();
        }
    }
}

/// The lease session failed or its operation was cut: marks the write fence, then publishes.
struct LossOnDrop(Option<LeaseLoss>);

impl Drop for LossOnDrop {
    fn drop(&mut self) {
        if let Some(loss) = &self.0 {
            loss.mark();
            loss.publish();
        }
    }
}

/// Owns the dedicated lock session. Dropping it closes that session, never
/// returning it to the connection pool. Release invalidates authority first.
pub struct ActiveDaemonLease {
    pool: Arc<Pool>,
    application_name: String,
    deployment_token: String,
    authority: Option<Authority>,
    held_before: bool,
    retirement: EpochRetirement,
    state: watch::Sender<LeaseState>,
    lifetime_open: bool,
    heartbeat_timeout: Duration,
}

enum EpochRetirement {
    Unmanaged,
    Required,
    Installed(Box<dyn Fn() + Send + Sync>),
}

impl ActiveDaemonLease {
    pub fn new(
        pool: Arc<Pool>,
        machine_id: &str,
        deployment_token: &str,
        mode: LeaseMode,
    ) -> Result<Self> {
        if mode == LeaseMode::Node {
            bail!("node mode cannot acquire a hub singleton lease");
        }
        if machine_id.is_empty()
            || !machine_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || deployment_token.is_empty()
        {
            bail!("lease requires a valid machine identity and deployment token");
        }
        let instance = Uuid::new_v4().simple().to_string();
        let application_name = format!("{APPLICATION_PREFIX}{machine_id}:{}", &instance[..8]);
        // PostgreSQL truncates application_name at 63 bytes. Refuse ambiguous
        // identities rather than relying on a silently truncated instance ID.
        if application_name.len() > 63 {
            bail!("lease application identity exceeds PostgreSQL's 63-byte limit");
        }
        let (state, _) = watch::channel(LeaseState::Standby);
        Ok(Self {
            pool,
            application_name,
            deployment_token: deployment_token.into(),
            authority: None,
            held_before: false,
            retirement: EpochRetirement::Unmanaged,
            state,
            lifetime_open: false,
            heartbeat_timeout: DEFAULT_LEASE_HEARTBEAT_TIMEOUT,
        })
    }

    /// A runtime with recovery must install its retirement before any replacement epoch.
    pub(crate) fn require_retirement(&mut self) {
        self.retirement = EpochRetirement::Required;
    }

    pub(crate) fn on_fresh_epoch(&mut self, retire: impl Fn() + Send + Sync + 'static) {
        self.retirement = EpochRetirement::Installed(Box::new(retire));
    }

    #[cfg(test)]
    pub(crate) fn observe_retirement(&mut self, observe: impl Fn() + Send + Sync + 'static) {
        let EpochRetirement::Installed(retire) =
            std::mem::replace(&mut self.retirement, EpochRetirement::Required)
        else {
            panic!("the fixture must install recovery first");
        };
        self.on_fresh_epoch(move || {
            observe();
            retire();
        });
    }

    /// Sets the deadline for a supervised heartbeat's reply.
    pub fn with_heartbeat_timeout(mut self, timeout: Duration) -> Self {
        self.heartbeat_timeout = timeout;
        self
    }

    /// Whether a lifetime begun by `begin_lifetime` has not yet been ended by the next one.
    pub fn lifetime_open(&self) -> bool {
        self.lifetime_open
    }

    pub fn subscribe(&self) -> watch::Receiver<LeaseState> {
        self.state.subscribe()
    }

    /// The handle that publishes this lease as lost; it needs no lease lock to publish.
    pub fn loss(&self) -> LeaseLoss {
        LeaseLoss {
            state: self.state.clone(),
            fence: self.write_fence(),
        }
    }

    pub fn application_name(&self) -> &str {
        &self.application_name
    }

    /// None unless the session is open and the watch reads Active.
    pub fn fence(&self) -> Option<&Fence> {
        self.authority
            .as_ref()
            .filter(|owner| !owner.client.is_closed())
            .filter(|_| *self.state.borrow() == LeaseState::Active)
            .map(|owner| &owner.fence)
    }

    /// The write fence a lifetime admitted on this lease binds its guarded transactions to:
    /// the deployment's token and the epoch its installed authority holds. None only without an
    /// authority. Every fence of one acquisition shares its mark, so a lost lease refuses their
    /// writes at once. A deliberate end leaves them passing until a successor rotates the epoch.
    pub fn write_fence(&self) -> Option<WriteFence> {
        self.authority
            .as_ref()
            .map(|owner| owner.write_fence.clone())
    }

    /// Uses gcore's bounded connection/TLS contract, then detaches the session.
    /// The dedicated lease control plane uses bootstrap credentials, matching
    /// Python's lease connection. RESET ROLE never touches a recyclable session.
    pub(crate) async fn connect(&self, name: &str) -> Result<ClientWrapper> {
        let client = deadpool_postgres::Object::take(self.pool.get().await?);
        timeout(OPERATION_TIMEOUT, async {
            // A disconnected backend waiting on a table lock may not observe
            // socket EOF until its statement completes. Bound work server-side
            // too, so cancellation cannot strand the singleton lock forever.
            client
                .batch_execute("RESET ROLE; SET statement_timeout = '5s'")
                .await?;
            client
                .query_one("SELECT set_config('application_name', $1, false)", &[&name])
                .await?;
            anyhow::Ok(())
        })
        .await??;
        Ok(client)
    }

    /// Acquisition outside the run loop, refused while a lease lifetime is open.
    pub async fn try_acquire(&mut self) -> Result<bool> {
        if self.lifetime_open {
            bail!(LIFETIME_OPEN);
        }
        self.acquire().await
    }

    /// A failed lock attempt never writes deployment_runtime. Cancellation
    /// before authority installation drops the detached connection and lock.
    /// Every `Err` and `Ok(false)` leaves the slot empty.
    async fn acquire(&mut self) -> Result<bool> {
        if self.authority.is_some() {
            if *self.state.borrow() != LeaseState::Lost {
                self.heartbeat().await?;
                return Ok(true);
            }
            // A loss published through `LeaseLoss` leaves the session; its authority is spent,
            // so it is released before a fresh acquisition rotates the fence.
            self.release().await?;
        }
        // One bound covers checkout, connect and the lock attempt, so a waiting pool
        // cannot push an attempt past the operation bound.
        let attempt = timeout(OPERATION_TIMEOUT, async {
            let mut client = self.connect(&self.application_name).await?;
            let keys = resolve_keys(&client).await?;
            let row = client
                .query_one(
                    "SELECT pg_try_advisory_lock($1, $2), pg_backend_pid()",
                    &[&keys.0, &keys.1],
                )
                .await?;
            let acquired: bool = row.try_get(0)?;
            if !acquired {
                return Ok(None);
            }
            let pid: i32 = row.try_get(1)?;
            let mut bytes = [0u8; 32];
            rand::rngs::OsRng.try_fill_bytes(&mut bytes)?;
            let secret: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let transaction = client.transaction().await?;
            let row = transaction
                .query_one(
                    "INSERT INTO deployment_runtime \
                     (deployment_token, fencing_epoch, grant_signing_secret, epoch_updated_at) \
                     VALUES ($1, 1, $2, clock_timestamp()) \
                     ON CONFLICT (deployment_token) DO UPDATE SET \
                     fencing_epoch = deployment_runtime.fencing_epoch + 1, \
                     grant_signing_secret = EXCLUDED.grant_signing_secret, \
                     epoch_updated_at = clock_timestamp() \
                     RETURNING fencing_epoch, grant_signing_secret",
                    &[&self.deployment_token, &secret],
                )
                .await?;
            let fence = Fence {
                epoch: row.try_get(0)?,
                signing_secret: row.try_get(1)?,
            };
            transaction.commit().await?;
            anyhow::Ok(Some(Authority {
                client,
                write_fence: WriteFence::new(&self.deployment_token, fence.epoch),
                fence,
                pid,
                keys,
            }))
        })
        .await??;
        let Some(authority) = attempt else {
            return Ok(false);
        };
        // The previous session can already be gone, even after several failed attempts.
        // Retire its results before exposing either the new fence or Active.
        if self.held_before {
            match &self.retirement {
                EpochRetirement::Unmanaged => {}
                EpochRetirement::Required => {
                    tracing::error!(target: "gobby.lease", "lease epoch retirement is missing");
                    bail!("lease epoch retirement is missing");
                }
                EpochRetirement::Installed(retire) => retire(),
            }
        }
        self.held_before = true;
        self.authority = Some(authority);
        self.state.send_replace(LeaseState::Active);
        Ok(true)
    }

    /// The run loop's only acquisition. Ends `previous` and begins the next lifetime in one
    /// critical section, so the gate is never clear over a spent authority.
    /// `previous` must be a lifetime this lease issued: a token from another lease is refused
    /// before any acquisition and leaves this lease unchanged.
    pub async fn begin_lifetime(
        &mut self,
        previous: Option<LeaseLifetime>,
    ) -> Result<Option<LeaseLifetime>> {
        match &previous {
            None if self.lifetime_open => bail!(LIFETIME_OPEN),
            Some(token) if !token.loss.state.same_channel(&self.state) => {
                bail!("the lease lifetime passed to begin_lifetime was issued by another lease")
            }
            _ => {}
        }
        // `previous` is still unended here: a cancelled acquisition abandons it. The result is
        // bound, not propagated, so the `Err` path ends `previous` and clears the gate too.
        let acquired = self.acquire().await;
        if let Some(mut previous) = previous {
            previous.ended = true;
        }
        self.lifetime_open = matches!(acquired, Ok(true));
        Ok(acquired?.then(|| LeaseLifetime {
            loss: self.loss(),
            ended: false,
        }))
    }

    /// Removes authority while awaiting I/O, so cancelling this operation also
    /// fails closed instead of retaining an unverified lease session. A lease published
    /// Lost fails without touching its session.
    pub async fn heartbeat(&mut self) -> Result<()> {
        self.heartbeat_with_deadline(None).await
    }

    /// Verifies the same lease session while allowing a slow supervised reply.
    pub(crate) async fn supervised_heartbeat(
        &mut self,
        transition: watch::Receiver<bool>,
    ) -> Result<()> {
        self.heartbeat_with_deadline(Some(transition)).await
    }

    async fn heartbeat_with_deadline(
        &mut self,
        transition: Option<watch::Receiver<bool>>,
    ) -> Result<()> {
        if self.authority.is_some() && *self.state.borrow() == LeaseState::Lost {
            return Err(LeaseFailure::PublishedLost.into());
        }
        let loss = self.loss();
        let Some(owner) = self.authority.take() else {
            return Err(LeaseFailure::NotHeld.into());
        };
        let mut loss = LossOnDrop(Some(loss));
        let started = Instant::now();
        let reply = async {
            owner.client.simple_query("SELECT 1").await?;
            anyhow::Ok(())
        };
        if let Some(transition) = transition {
            let pool = Arc::clone(&self.pool);
            let (pid, keys) = (owner.pid, owner.keys);
            await_supervised_reply(
                reply,
                |deadline| lock_check(Arc::clone(&pool), pid, keys, deadline),
                transition,
                started,
                self.heartbeat_timeout,
            )
            .await?;
        } else {
            timeout_at(started + OPERATION_TIMEOUT, reply).await??;
        }
        let took = started.elapsed();
        if took > SLOW_HEARTBEAT {
            tracing::warn!(
                target: "gobby.lease",
                "lease heartbeat answered after {} ms, over the {} ms bound",
                took.as_millis(),
                SLOW_HEARTBEAT.as_millis()
            );
        }
        self.authority = Some(owner);
        loss.0 = None;
        Ok(())
    }

    /// Runs `f` in one transaction on the session that holds the lease's advisory lock, with
    /// `statement_timeout` and `lock_timeout` set for that transaction only, so the session's own
    /// timeouts hold again after its COMMIT or ROLLBACK.
    ///
    /// The authority is taken out while the transaction runs, as [`Self::heartbeat`] does, so a
    /// dropped future or a connection error publishes the loss and closes the session. No
    /// authority, a published loss, or a failed session is [`FencedError::Lost`]; an error `f`
    /// returns on a live session is [`FencedError::Inner`], after a ROLLBACK.
    pub async fn run_fenced<T, E>(
        &mut self,
        statement_timeout: Duration,
        lock_timeout: Duration,
        f: impl for<'t> FnOnce(&'t Transaction<'t>, &'t Fence) -> BoxFuture<'t, Result<T, E>>,
    ) -> Result<T, FencedError<E>> {
        if self.authority.is_some() && *self.state.borrow() == LeaseState::Lost {
            return Err(FencedError::Lost(LeaseFailure::PublishedLost.into()));
        }
        let loss = self.loss();
        let Some(mut owner) = self.authority.take() else {
            return Err(FencedError::Lost(LeaseFailure::NotHeld.into()));
        };
        // Dropped with the owner on any loss, so the session and its lock end together.
        let mut loss = LossOnDrop(Some(loss));
        let outcome = fenced(&mut owner, statement_timeout, lock_timeout, f).await;
        if !matches!(outcome, Err(FencedError::Lost(_))) && !owner.client.is_closed() {
            self.authority = Some(owner);
            loss.0 = None;
            return outcome;
        }
        match outcome {
            Err(FencedError::Lost(error)) => Err(FencedError::Lost(error)),
            _ => Err(FencedError::Lost(LeaseFailure::SessionClosed.into())),
        }
    }

    /// The lease session's current value of the setting `name`, read outside any transaction.
    #[cfg(test)]
    pub(crate) async fn session_setting(&mut self, name: &str) -> Result<String> {
        let Some(owner) = &self.authority else {
            return Err(LeaseFailure::NotHeld.into());
        };
        Ok(owner
            .client
            .query_one("SELECT current_setting($1)", &[&name])
            .await?
            .try_get(0)?)
    }

    pub async fn release(&mut self) -> Result<()> {
        let owner = self.authority.take();
        self.state.send_replace(LeaseState::Standby);
        if let Some(owner) = owner {
            // Dropping the session also releases the lock if explicit unlock
            // fails or this future is cancelled.
            let keys = timeout(OPERATION_TIMEOUT, resolve_keys(&owner.client)).await??;
            timeout(
                OPERATION_TIMEOUT,
                owner
                    .client
                    .query_one("SELECT pg_advisory_unlock($1, $2)", &[&keys.0, &keys.1]),
            )
            .await??;
        }
        Ok(())
    }
}

impl Drop for ActiveDaemonLease {
    fn drop(&mut self) {
        self.authority = None;
        self.state.send_replace(LeaseState::Standby);
    }
}

/// One fenced transaction on `owner`'s session: the transaction-local timeouts, `f`, then COMMIT,
/// or ROLLBACK after `f`'s error. A statement of the fence's own that fails is a lost session; a
/// ROLLBACK that fails turns `f`'s error into one too.
async fn fenced<T, E>(
    owner: &mut Authority,
    statement_timeout: Duration,
    lock_timeout: Duration,
    f: impl for<'t> FnOnce(&'t Transaction<'t>, &'t Fence) -> BoxFuture<'t, Result<T, E>>,
) -> Result<T, FencedError<E>> {
    let lost = |error: anyhow::Error| FencedError::Lost(error);
    let transaction = timeout(OPERATION_TIMEOUT, owner.client.transaction())
        .await
        .map_err(|elapsed| lost(elapsed.into()))?
        .map_err(|error| lost(error.into()))?;
    let local = format!(
        "SET LOCAL statement_timeout = '{}ms'; SET LOCAL lock_timeout = '{}ms'",
        statement_timeout.as_millis(),
        lock_timeout.as_millis()
    );
    timeout(OPERATION_TIMEOUT, transaction.batch_execute(&local))
        .await
        .map_err(|elapsed| lost(elapsed.into()))?
        .map_err(|error| lost(error.into()))?;
    match f(&transaction, &owner.fence).await {
        Ok(value) => {
            timeout(OPERATION_TIMEOUT, transaction.commit())
                .await
                .map_err(|elapsed| lost(elapsed.into()))?
                .map_err(|error| lost(error.into()))?;
            Ok(value)
        }
        Err(inner) => match timeout(OPERATION_TIMEOUT, transaction.rollback()).await {
            Ok(Ok(())) => Err(FencedError::Inner(inner)),
            Ok(Err(error)) => Err(lost(
                anyhow::Error::from(error).context(LeaseFailure::RollbackFailed),
            )),
            Err(elapsed) => Err(lost(
                anyhow::Error::from(elapsed).context(LeaseFailure::RollbackTimedOut),
            )),
        },
    }
}

/// Rounds of the heartbeat timeout after which an unanswered supervised heartbeat is lost,
/// whatever the lock check says.
const HEARTBEAT_HARD_ROUNDS: u32 = 4;

/// Whether the lease session still holds the lease lock, as a fresh connection sees it.
#[derive(Debug, PartialEq, Eq)]
enum LockCheck {
    Alive,
    Absent,
    /// The check did not answer; never read as absence.
    Inconclusive(String),
}

impl LockCheck {
    fn failed(error: &anyhow::Error) -> Self {
        Self::Inconclusive(gobby_core::postgres::error_class(error.as_ref()))
    }
}

/// Looks up the lease session's lock in `pg_locks` on a fresh pooled connection to the same
/// database, with checkout and query bounded by `deadline`.
async fn lock_check(pool: Arc<Pool>, pid: i32, keys: (i32, i32), deadline: Instant) -> LockCheck {
    let check = async {
        let client = pool.get().await?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                 AND objsubid = 2 AND granted AND pid = $1 \
                 AND classid = ($2::int4::int8 & 4294967295)::oid \
                 AND objid = ($3::int4::int8 & 4294967295)::oid)",
                &[&pid, &keys.0, &keys.1],
            )
            .await?;
        anyhow::Ok(row.try_get::<_, bool>(0)?)
    };
    match timeout_at(deadline, check).await {
        Ok(Ok(true)) => LockCheck::Alive,
        Ok(Ok(false)) => LockCheck::Absent,
        Ok(Err(error)) => LockCheck::failed(&error),
        Err(_) => LockCheck::Inconclusive("timed out".into()),
    }
}

#[derive(Debug)]
enum LeaseFailure {
    PublishedLost,
    NotHeld,
    SessionClosed,
    RollbackFailed,
    RollbackTimedOut,
    Deadline {
        kind: &'static str,
        elapsed_ms: u128,
    },
    LockAbsent(u128),
}

impl std::fmt::Display for LeaseFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PublishedLost => formatter.write_str("active-daemon lease was published as lost"),
            Self::NotHeld => formatter.write_str("active-daemon lease is not held"),
            Self::SessionClosed => {
                formatter.write_str("the lease session closed during a fenced transaction")
            }
            Self::RollbackFailed => {
                formatter.write_str("the lease session failed during a fenced transaction")
            }
            Self::RollbackTimedOut => {
                formatter.write_str("the lease session did not roll back a fenced transaction")
            }
            Self::Deadline { kind, elapsed_ms } => write!(
                formatter,
                "lease heartbeat unanswered at its {kind} deadline ({elapsed_ms} ms)"
            ),
            Self::LockAbsent(elapsed_ms) => write!(
                formatter,
                "lease heartbeat unanswered after {elapsed_ms} ms; the lease session no longer holds the lock"
            ),
        }
    }
}

impl std::error::Error for LeaseFailure {}

pub(crate) fn failure_class(error: &anyhow::Error) -> String {
    if let Some(failure) = error.downcast_ref::<LeaseFailure>() {
        if matches!(failure, LeaseFailure::RollbackFailed)
            && let Some(source) = error.chain().nth(1)
        {
            return format!("{failure}: {}", gobby_core::postgres::error_class(source));
        }
        return failure.to_string();
    }
    if error.is::<tokio::time::error::Elapsed>() {
        return "timed out".to_owned();
    }
    gobby_core::postgres::error_class(error.as_ref())
}

/// Waits for a supervised heartbeat's one reply. The query is never reissued. Each expired round
/// of `round` starts a lock check, bounded by one round and by the deadline: a session that still
/// holds the lock keeps waiting, a verified absence is a loss, and an inconclusive check keeps
/// waiting. The hard deadline (`HEARTBEAT_HARD_ROUNDS` rounds from `started`) ends the wait in
/// loss; a transition lowers it to `started + OPERATION_TIMEOUT`, the window the query had before
/// it. A transition goes first, then an elapsed deadline, so no reply or verdict is accepted after
/// the deadline.
async fn await_supervised_reply<R, P, F>(
    reply: R,
    mut check: P,
    mut transition: watch::Receiver<bool>,
    started: Instant,
    round: Duration,
) -> Result<()>
where
    R: Future<Output = Result<()>>,
    P: FnMut(Instant) -> F,
    F: Future<Output = LockCheck>,
{
    let mut end = started + round * HEARTBEAT_HARD_ROUNDS;
    let mut which = "hard";
    let mut transitioned = false;
    let mut next_round = started + round;
    let mut pending: Option<std::pin::Pin<Box<F>>> = None;
    tokio::pin!(reply);
    let deadline = |kind| {
        LeaseFailure::Deadline {
            kind,
            elapsed_ms: started.elapsed().as_millis(),
        }
        .into()
    };
    loop {
        tokio::select! {
            biased;
            () = async { drop(transition.wait_for(|transition| *transition).await) },
                if !transitioned =>
            {
                transitioned = true;
                let window = started + OPERATION_TIMEOUT;
                if window < end {
                    end = window;
                    which = "transition";
                }
            }
            () = tokio::time::sleep_until(end) => return Err(deadline(which)),
            answer = &mut reply => {
                if Instant::now() >= end {
                    return Err(deadline(which));
                }
                return answer;
            }
            verdict = async { pending.as_mut().expect("guarded by is_some").await },
                if pending.is_some() =>
            {
                pending = None;
                if Instant::now() >= end {
                    return Err(deadline(which));
                }
                let waited = started.elapsed().as_millis();
                match verdict {
                    LockCheck::Alive => tracing::warn!(
                        target: "gobby.lease",
                        "lease heartbeat unanswered after {waited} ms; \
                         the lease session still holds the lock"
                    ),
                    LockCheck::Absent => {
                        return Err(LeaseFailure::LockAbsent(waited).into());
                    }
                    LockCheck::Inconclusive(kind) => tracing::warn!(
                        target: "gobby.lease",
                        "lease heartbeat unanswered after {waited} ms; \
                         the lock check was inconclusive: {kind}"
                    ),
                }
                let now = Instant::now();
                while next_round <= now {
                    next_round += round;
                }
            }
            () = tokio::time::sleep_until(next_round), if pending.is_none() => {
                let bound = (Instant::now() + OPERATION_TIMEOUT.min(round)).min(end);
                pending = Some(Box::pin(check(bound)));
            }
        }
    }
}

pub(crate) async fn resolve_keys(client: &ClientWrapper) -> Result<(i32, i32)> {
    let row = client
        .query_one(
            "SELECT hashtext($1), hashtext(current_database())",
            &[&NAMESPACE],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

#[cfg(test)]
mod supervised_reply_tests {
    use super::*;

    const ROUND: Duration = Duration::from_millis(300);

    fn hard(started: Instant) -> Instant {
        started + ROUND * HEARTBEAT_HARD_ROUNDS
    }

    #[test]
    fn fixed_lease_loss_reasons_remain_diagnostic() {
        for (failure, expected) in [
            (
                LeaseFailure::PublishedLost,
                "active-daemon lease was published as lost",
            ),
            (LeaseFailure::NotHeld, "active-daemon lease is not held"),
            (
                LeaseFailure::SessionClosed,
                "the lease session closed during a fenced transaction",
            ),
            (
                LeaseFailure::RollbackFailed,
                "the lease session failed during a fenced transaction",
            ),
            (
                LeaseFailure::RollbackTimedOut,
                "the lease session did not roll back a fenced transaction",
            ),
        ] {
            assert_eq!(failure_class(&failure.into()), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inconclusive_lock_warning_omits_source_details() -> Result<()> {
        use tracing::instrument::WithSubscriber as _;

        let log = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log.reopen()?))
            .finish();
        let marker = "synthetic lock check source detail";
        let (_transition, quiet) = watch::channel(false);
        let result = await_supervised_reply(
            std::future::pending::<Result<()>>(),
            |_| async { LockCheck::failed(&std::io::Error::other(marker).into()) },
            quiet,
            Instant::now(),
            ROUND,
        )
        .with_subscriber(subscriber)
        .await;

        assert!(result.is_err());
        let rendered = std::fs::read_to_string(log.path())?;
        assert!(rendered.contains("the lock check was inconclusive: I/O Other"));
        assert!(!rendered.contains(marker));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_ready_exactly_at_the_hard_deadline_is_a_loss() {
        let (_transition, quiet) = watch::channel(false);
        let started = Instant::now();
        let end = hard(started);
        let reply = async move {
            tokio::time::sleep_until(end).await;
            anyhow::Ok(())
        };
        let error =
            await_supervised_reply(reply, |_| async { LockCheck::Alive }, quiet, started, ROUND)
                .await
                .expect_err("a reply at the deadline is not accepted");
        assert!(error.to_string().contains("hard deadline"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_check_verdict_ready_exactly_at_the_hard_deadline_is_not_handled() {
        // Absent, not Alive: a verdict handled before the deadline would end in its own loss
        // reason, so only the deadline's reason shows the deadline went first.
        let (_transition, quiet) = watch::channel(false);
        let started = Instant::now();
        let end = hard(started);
        let check = move |_| async move {
            tokio::time::sleep_until(end).await;
            LockCheck::Absent
        };
        let error = await_supervised_reply(
            std::future::pending::<Result<()>>(),
            check,
            quiet,
            started,
            ROUND,
        )
        .await
        .expect_err("a verdict at the deadline is not accepted");
        assert!(error.to_string().contains("hard deadline"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_just_before_the_hard_deadline_is_an_answer() {
        let (_transition, quiet) = watch::channel(false);
        let started = Instant::now();
        let end = hard(started);
        let reply = async move {
            tokio::time::sleep_until(end - Duration::from_millis(1)).await;
            anyhow::Ok(())
        };
        let result =
            await_supervised_reply(reply, |_| async { LockCheck::Alive }, quiet, started, ROUND)
                .await;
        assert!(
            result.is_ok(),
            "a reply before the deadline is an answer: {result:?}"
        );
    }
}
