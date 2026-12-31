//! The daemon's native PostgreSQL pools, each built lazily at its share of the native
//! budget, and the budget outcome read from the hub.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::database_concurrency::pool_budget::{
    DEFAULT_POOL_SHARE, NATIVE_POOL_MAX_SIZE_KEY, NATIVE_POOL_SHARE_KEY, PoolBudget, StoredKeys,
    resolve_pool_budget,
};
use gobby_core::database_concurrency::{BOOTSTRAP_POOL_SIZE, NativeControlPools, PostgresCapacity};
use gobby_core::postgres_pool::{Pool, PoolSettings, RECYCLE_TIMEOUT_KEY, default_recycle_timeout};
use gobby_core::write_fence::WriteFence;
use serde_json::Value;

/// The pools that exist while the native runtime holds the lease.
pub struct NativePools {
    /// Lease-scoped work: `gobby-gdaemon-active`.
    pub active: Arc<Pool>,
    /// Terminal writes, built only when the daemon owns the terminals.
    pub terminal_writes: Option<Arc<Pool>>,
    /// The terminal epoch authority, built only when the daemon owns the terminals.
    pub terminal_authority: Option<Arc<Pool>>,
}

/// Publishes the allocated active pool to consumers of the admitted lease.
#[derive(Default)]
pub(crate) struct ActiveLeasePool(RwLock<Option<Arc<Pool>>>);

impl ActiveLeasePool {
    pub(crate) fn publish(&self, pool: Option<Arc<Pool>>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = pool;
    }

    pub(crate) fn bind(self: &Arc<Self>, pool: Arc<Pool>) -> ActiveLeasePoolBinding {
        self.publish(Some(pool));
        ActiveLeasePoolBinding(Arc::clone(self))
    }

    pub(crate) fn get(&self) -> Option<Arc<Pool>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Held by the active services until lease teardown.
pub(crate) struct ActiveLeasePoolBinding(Arc<ActiveLeasePool>);

impl Drop for ActiveLeasePoolBinding {
    fn drop(&mut self) {
        self.0.publish(None);
    }
}

/// Database wait bound for native lease checkouts and front-door key lookups.
pub(crate) const CONTROL_DB_WAIT: Duration = Duration::from_secs(2);

/// The degraded name of a pool budget that could not be read.
const DEGRADED_POOL: &str = "database_pool";
const SERVE_ACQUIRE_TIMEOUT_KEY: &str = "database_concurrency.serve_pool_acquire_timeout_ms";

/// The keys whose stored values size the pools, in [`StoredKeys`] field order.
const BUDGET_KEYS: [&str; 5] = [
    "database_concurrency.pool_max_size",
    "database_concurrency.executor_max_workers",
    "database_concurrency.coverage_max_concurrency",
    NATIVE_POOL_SHARE_KEY,
    NATIVE_POOL_MAX_SIZE_KEY,
];

/// The stored reset bound, in milliseconds, that pools built after the start read take.
/// The key is restart-required, so one process holds one value; 0 until the read resolves
/// it, and those pools keep the registry default.
static RECYCLE_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);

/// Builds one lazy pool at the default share so startup never reserves storage for a
/// potentially large configured size before any connections exist.
fn build(url: &str, application_name: &str, acquire_timeout: Duration) -> Result<Pool> {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: usize::try_from(DEFAULT_POOL_SHARE)?,
            application_name: application_name.into(),
            acquire_timeout,
        },
    )?;
    match RECYCLE_TIMEOUT_MS.load(Ordering::Relaxed) {
        0 => {}
        configured => pool.set_recycle_timeout(Duration::from_millis(configured)),
    }
    Ok(pool)
}

/// Parses a stored [`RECYCLE_TIMEOUT_KEY`] value as strict JSON. An absent value is the
/// registry default and a JSON integer of 1 or more is milliseconds; any other value,
/// including 0, a negative, a boolean, a string or a float, is `None`.
pub fn parse_recycle_timeout(raw: Option<&str>) -> Option<Duration> {
    let Some(raw) = raw else {
        return Some(default_recycle_timeout());
    };
    match serde_json::from_str::<Value>(raw).ok()? {
        Value::Number(number) => number
            .as_u64()
            .filter(|millis| *millis >= 1)
            .map(Duration::from_millis),
        _ => None,
    }
}

async fn read_pool_timeout(pool: &Pool, key: &str) -> Result<Option<String>> {
    let client = pool.get().await?;
    let row = client
        .query_opt("SELECT value FROM config_store WHERE key = $1", &[&key])
        .await
        .context("reading the stored pool timeout")?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

/// Reads the stored reset bound and applies it to `pool` and to every pool built after.
/// An unreadable or invalid value applies the registry default and returns `false`.
pub async fn apply_recycle_timeout(pool: &Pool) -> bool {
    let stored = read_pool_timeout(pool, RECYCLE_TIMEOUT_KEY)
        .await
        .ok()
        .and_then(|raw| parse_recycle_timeout(raw.as_deref()));
    let valid = stored.is_some();
    let bound = stored.unwrap_or_else(default_recycle_timeout);
    let millis = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX);
    RECYCLE_TIMEOUT_MS.store(millis, Ordering::Relaxed);
    pool.set_recycle_timeout(bound);
    valid
}

/// Marks a resolved budget degraded when a stored timeout was unusable.
fn with_timeout_bounds(outcome: PoolOutcome, timeouts_valid: bool) -> PoolOutcome {
    match outcome {
        PoolOutcome::Ready(mut budget) if !timeouts_valid => {
            budget.degraded.get_or_insert(DEGRADED_POOL);
            PoolOutcome::Ready(budget)
        }
        outcome => outcome,
    }
}

/// The serve pool, `gobby-gdaemon`, which the front door's families share.
pub fn build_serve(url: &str) -> Result<Pool> {
    build(
        url,
        "gobby-gdaemon",
        Duration::from_millis(default_serve_acquire_timeout_ms().get()),
    )
}

fn default_serve_acquire_timeout_ms() -> NonZeroU64 {
    gobby_core::config::exact_key_default(SERVE_ACQUIRE_TIMEOUT_KEY)
        .and_then(Value::as_u64)
        .and_then(NonZeroU64::new)
        .expect("registered serve pool acquire timeout must be a positive integer")
}

async fn apply_serve_acquire_timeout(pool: &Pool) -> bool {
    let default = default_serve_acquire_timeout_ms();
    let stored = read_pool_timeout(pool, SERVE_ACQUIRE_TIMEOUT_KEY)
        .await
        .ok()
        .and_then(|raw| match raw {
            Some(raw) => serde_json::from_str::<NonZeroU64>(&raw).ok(),
            None => Some(default),
        });
    pool.set_acquire_timeout_ms(stored.unwrap_or(default));
    stored.is_some()
}

/// The share for lease pools when startup did or did not resolve a budget.
pub(crate) fn lease_pool_share(budget: Option<&PoolBudget>) -> u32 {
    budget.map_or(DEFAULT_POOL_SHARE, |budget| budget.share)
}

pub fn control_pool_caps(budget: Option<&PoolBudget>) -> NativeControlPools {
    budget.map_or(
        NativeControlPools {
            active: DEFAULT_POOL_SHARE,
            terminal_writes: DEFAULT_POOL_SHARE,
            terminal_authority: DEFAULT_POOL_SHARE,
        },
        |budget| budget.resolution.native_control_pools,
    )
}

fn build_control(url: &str, name: &str, fence: Option<&WriteFence>, size: u32) -> Result<Pool> {
    let pool = build(url, name, CONTROL_DB_WAIT)?;
    pool.grow_at_startup(usize::try_from(size)?)?;
    Ok(match fence {
        Some(fence) => pool.with_fence(fence.clone()),
        None => pool,
    })
}

pub(crate) fn build_active_pool(url: &str, fence: Option<&WriteFence>, size: u32) -> Result<Pool> {
    build_control(url, "gobby-gdaemon-active", fence, size)
}

/// The lease-scoped pools. The caller binds the serving pool to the lease before
/// sharing it. Separate control pools use the same lease fence and their own caps.
pub fn build_set(
    url: &str,
    owner: bool,
    fence: Option<&WriteFence>,
    caps: NativeControlPools,
    serve: Option<&Arc<Pool>>,
) -> Result<NativePools> {
    if caps.active == 0 {
        let pool = serve.context("a shared native pool requires the serving pool")?;
        return Ok(NativePools {
            active: Arc::clone(pool),
            terminal_writes: owner.then(|| Arc::clone(pool)),
            terminal_authority: owner.then(|| Arc::clone(pool)),
        });
    }
    let active = Arc::new(build_active_pool(url, fence, caps.active)?);
    if !owner {
        return Ok(NativePools {
            active,
            terminal_writes: None,
            terminal_authority: None,
        });
    }
    Ok(NativePools {
        active,
        terminal_writes: Some(Arc::new(build_control(
            url,
            "gobby-gdaemon-terminal-writes",
            fence,
            caps.terminal_writes,
        )?)),
        terminal_authority: Some(Arc::new(build_control(
            url,
            "gobby-gdaemon-terminals",
            fence,
            caps.terminal_authority,
        )?)),
    })
}

/// What the budget read at start decided.
#[derive(Debug)]
pub enum PoolOutcome {
    /// The budget resolved; its `degraded` mark says whether every pool gets its share.
    Ready(PoolBudget),
    /// The read failed, so the pools run without a resolved budget.
    Degraded { reason: &'static str },
    /// The stored values are refused by the resolver.
    Refused { message: String },
}

/// Reads the stored budget and share keys and the hub's connection capacity,
/// each on its own checkout, one after the other, so the read holds one connection at a
/// time.
pub async fn read_budget_inputs(pool: &Pool) -> Result<(StoredKeys, PostgresCapacity)> {
    let stored = read_stored_keys(pool).await?;
    let capacity = read_capacity(pool).await?;
    Ok((stored, capacity))
}

async fn read_stored_keys(pool: &Pool) -> Result<StoredKeys> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT key, value FROM config_store WHERE key = ANY($1)",
            &[&BUDGET_KEYS.as_slice()],
        )
        .await
        .context("reading the stored database_concurrency keys")?;
    let mut values: [Option<String>; BUDGET_KEYS.len()] = Default::default();
    for row in rows {
        let key: String = row.try_get(0)?;
        let value: String = row.try_get(1)?;
        if let Some(index) = BUDGET_KEYS.iter().position(|known| *known == key) {
            values[index] = Some(value);
        }
    }
    let [
        pool_max_size,
        executor_max_workers,
        coverage_max_concurrency,
        native_pool_share,
        native_pool_max_size,
    ] = values;
    Ok(StoredKeys {
        pool_max_size,
        executor_max_workers,
        coverage_max_concurrency,
        native_pool_share,
        native_pool_max_size,
    })
}

/// The server's connection settings, read as the Python hub reads them: the two required
/// settings must be reported, and `reserved_connections` is 0 on a server without it.
async fn read_capacity(pool: &Pool) -> Result<PostgresCapacity> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT name, setting FROM pg_settings WHERE name IN \
             ('max_connections', 'superuser_reserved_connections', 'reserved_connections')",
            &[],
        )
        .await
        .context("reading the hub's connection settings")?;
    let mut settings = std::collections::BTreeMap::new();
    for row in rows {
        let name: String = row.try_get(0)?;
        let setting: String = row.try_get(1)?;
        let value: u32 = setting
            .parse()
            .with_context(|| format!("PostgreSQL setting {name} is not a count: {setting}"))?;
        settings.insert(name, value);
    }
    let required = |name: &str| {
        settings
            .get(name)
            .copied()
            .with_context(|| format!("PostgreSQL did not report {name}"))
    };
    Ok(PostgresCapacity {
        max_connections: required("max_connections")?,
        superuser_reserved_connections: required("superuser_reserved_connections")?,
        reserved_connections: settings.get("reserved_connections").copied().unwrap_or(0),
    })
}

/// The outcome of one budget read: a refusal of the stored values is `Refused`, and a
/// failed read is `Degraded`.
pub fn outcome_for(read: Result<(StoredKeys, PostgresCapacity)>, cpu_count: u32) -> PoolOutcome {
    let Ok((stored, capacity)) = read else {
        return PoolOutcome::Degraded {
            reason: DEGRADED_POOL,
        };
    };
    match resolve_pool_budget(&stored, &capacity, cpu_count) {
        Ok(budget) => PoolOutcome::Ready(budget),
        Err(error) => PoolOutcome::Refused {
            message: error.to_string(),
        },
    }
}

fn apply_serve_capacity(pool: &Pool, budget: &PoolBudget) -> Result<()> {
    let max_size = budget
        .resolution
        .native_pool_max_size
        .max(BOOTSTRAP_POOL_SIZE);
    pool.grow_at_startup(usize::try_from(max_size)?)?;
    Ok(())
}

/// Applies the stored serve bounds and resolved share before admission. An unusable
/// timeout runs on its default and degrades the pool.
pub async fn resolve_outcome(pool: &Pool, cpu_count: u32) -> PoolOutcome {
    let recycle_valid = apply_recycle_timeout(pool).await;
    let acquire_valid = apply_serve_acquire_timeout(pool).await;
    let outcome = outcome_for(read_budget_inputs(pool).await, cpu_count);
    if let PoolOutcome::Ready(budget) = &outcome
        && let Err(error) = apply_serve_capacity(pool, budget)
    {
        return PoolOutcome::Refused {
            message: error.to_string(),
        };
    }
    with_timeout_bounds(outcome, recycle_valid && acquire_valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAZY_URL: &str = "postgresql://gobby_daemon_runtime@127.0.0.1:9/gobby";

    fn capacity() -> PostgresCapacity {
        PostgresCapacity {
            max_connections: 100,
            superuser_reserved_connections: 3,
            reserved_connections: 0,
        }
    }

    fn max_sizes(pools: &NativePools) -> Vec<Option<usize>> {
        vec![
            Some(pools.active.status().max_size),
            pools
                .terminal_writes
                .as_ref()
                .map(|pool| pool.status().max_size),
            pools
                .terminal_authority
                .as_ref()
                .map(|pool| pool.status().max_size),
        ]
    }

    #[tokio::test]
    async fn built_pools_take_their_share() {
        let serve = build_serve(LAZY_URL).expect("the serve pool builds lazily");
        assert_eq!(serve.status().max_size, 2);

        let owner = build_set(LAZY_URL, true, None, control_pool_caps(None), None)
            .expect("the owner set builds lazily");
        assert_eq!(max_sizes(&owner), vec![Some(2), Some(2), Some(2)]);

        let follower = build_set(LAZY_URL, false, None, control_pool_caps(None), None)
            .expect("the follower set builds lazily");
        assert_eq!(max_sizes(&follower), vec![Some(2), None, None]);
    }

    #[tokio::test]
    async fn degraded_owner_controls_fit_the_resolved_budget() {
        let keys = StoredKeys {
            pool_max_size: Some("64".into()),
            native_pool_share: Some("8".into()),
            ..StoredKeys::default()
        };
        let capacity = PostgresCapacity {
            max_connections: 100,
            superuser_reserved_connections: 3,
            reserved_connections: 0,
        };
        let outcome = outcome_for(Ok((keys, capacity)), 8);
        let PoolOutcome::Ready(budget) = outcome else {
            panic!("eight native slots must admit the minimum owner set: {outcome:?}");
        };
        assert_eq!(budget.native_budget, 8);
        assert_eq!(budget.degraded, Some("database_pool"));
        let serve = build_serve(LAZY_URL).expect("the serve pool builds lazily");
        apply_serve_capacity(&serve, &budget).expect("apply the serving cap");
        assert_eq!(serve.status().max_size, 2);
        let owner = build_set(LAZY_URL, true, None, control_pool_caps(Some(&budget)), None)
            .expect("the owner set builds lazily");
        assert_eq!(max_sizes(&owner), vec![Some(2), Some(2), Some(2)]);
    }

    #[tokio::test]
    async fn seven_native_slots_share_one_actual_pool() -> Result<()> {
        let keys = StoredKeys {
            pool_max_size: Some("65".into()),
            native_pool_share: Some("8".into()),
            ..StoredKeys::default()
        };
        let capacity = PostgresCapacity {
            max_connections: 100,
            superuser_reserved_connections: 3,
            reserved_connections: 0,
        };
        let budget = resolve_pool_budget(&keys, &capacity, 8)?;
        assert_eq!(budget.native_budget, 7);
        let serve = Arc::new(build_serve(LAZY_URL)?);
        apply_serve_capacity(&serve, &budget)?;
        let owner = build_set(
            LAZY_URL,
            true,
            None,
            control_pool_caps(Some(&budget)),
            Some(&serve),
        )?;

        assert_eq!(serve.status().max_size, 7);
        assert!(Arc::ptr_eq(&owner.active, &serve));
        assert!(Arc::ptr_eq(
            &owner.terminal_writes.context("terminal writes pool")?,
            &serve
        ));
        assert!(Arc::ptr_eq(
            &owner
                .terminal_authority
                .context("terminal authority pool")?,
            &serve
        ));
        Ok(())
    }

    #[tokio::test]
    async fn full_native_budget_builds_the_redistributed_caps() -> Result<()> {
        let keys = StoredKeys {
            pool_max_size: Some("40".into()),
            native_pool_share: Some("8".into()),
            ..StoredKeys::default()
        };
        let capacity = PostgresCapacity {
            max_connections: 100,
            superuser_reserved_connections: 3,
            reserved_connections: 0,
        };
        let budget = resolve_pool_budget(&keys, &capacity, 8)?;
        let serve = build_serve(LAZY_URL)?;
        apply_serve_capacity(&serve, &budget)?;
        let owner = build_set(LAZY_URL, true, None, control_pool_caps(Some(&budget)), None)?;

        assert_eq!(serve.status().max_size, 16);
        assert_eq!(max_sizes(&owner), vec![Some(8), Some(4), Some(4)]);
        Ok(())
    }

    #[test]
    fn outcome_for_separates_refusal_from_degradation() {
        let refused_keys = StoredKeys {
            pool_max_size: Some("\"72\"".into()),
            ..StoredKeys::default()
        };
        let refused = outcome_for(Ok((refused_keys, capacity())), 8);
        assert!(
            matches!(refused, PoolOutcome::Refused { .. }),
            "a stored string integer is refused: {refused:?}"
        );

        let degraded = outcome_for(Err(anyhow::anyhow!("unreachable")), 8);
        assert!(
            matches!(
                degraded,
                PoolOutcome::Degraded {
                    reason: "database_pool"
                }
            ),
            "a failed read is degraded: {degraded:?}"
        );
    }

    #[test]
    fn parse_recycle_timeout_takes_only_positive_integers() {
        assert_eq!(parse_recycle_timeout(None), Some(default_recycle_timeout()));
        assert_eq!(
            parse_recycle_timeout(Some("250")),
            Some(Duration::from_millis(250))
        );
        for invalid in [
            "0", "-1", "true", "false", "\"auto\"", "\"250\"", "1.5", "null", "x",
        ] {
            assert_eq!(parse_recycle_timeout(Some(invalid)), None, "{invalid}");
        }
    }

    #[test]
    fn an_unusable_recycle_bound_degrades_a_ready_budget() {
        let ready = || {
            let stored = StoredKeys::default();
            PoolOutcome::Ready(
                resolve_pool_budget(&stored, &capacity(), 8).expect("the defaults resolve"),
            )
        };
        let PoolOutcome::Ready(kept) = with_timeout_bounds(ready(), true) else {
            panic!("a usable bound keeps the outcome");
        };
        assert_eq!(kept.degraded, None);
        let PoolOutcome::Ready(marked) = with_timeout_bounds(ready(), false) else {
            panic!("an unusable bound keeps the budget");
        };
        assert_eq!(marked.degraded, Some("database_pool"));
    }
}
