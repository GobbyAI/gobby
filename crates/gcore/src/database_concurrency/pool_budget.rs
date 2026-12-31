//! The native pool budget and share, resolved from stored `database_concurrency` keys
//! and the hub's capacity.

use serde_json::Value;

use super::{
    ConcurrencyValue, DatabaseConcurrencyConfig, DatabaseConcurrencyError,
    DatabaseConcurrencyResolution, MINIMUM_SHARE, NativeControlPools, PostgresCapacity,
    configured_or_auto, resolve_database_concurrency,
};

/// The stored key for the connection share of each native pool.
pub const NATIVE_POOL_SHARE_KEY: &str = "database_concurrency.native_pool_share";
pub const NATIVE_POOL_MAX_SIZE_KEY: &str = "database_concurrency.native_pool_max_size";

/// The connection share each native pool takes when no override is stored.
pub const DEFAULT_POOL_SHARE: u32 = 2;

/// The native pools that share the budget: serve, active, terminal writes and terminal
/// authority.
const NATIVE_POOL_COUNT: u32 = 4;

/// The raw text of each key as stored in `config_store.value`; `None` when no row exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredKeys {
    pub pool_max_size: Option<String>,
    pub executor_max_workers: Option<String>,
    pub coverage_max_concurrency: Option<String>,
    pub native_pool_share: Option<String>,
    pub native_pool_max_size: Option<String>,
}

/// The resolved budget and the share each native pool takes of it.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolBudget {
    /// The resolver's full output.
    pub resolution: DatabaseConcurrencyResolution,
    /// The connections left for the native pools.
    pub native_budget: u32,
    /// The configured ceiling for each control pool.
    pub share: u32,
    /// `Some("database_pool")` when capacity is below the configured native allocation.
    pub degraded: Option<&'static str>,
}

/// Parses one stored value as strict JSON. An absent value is automatic; the JSON string
/// `"auto"` is automatic; a JSON integer of 1 or more is explicit. A JSON integer below 1
/// is `NonPositiveValue`, and any other text is `InvalidStoredValue`.
pub fn parse_stored(
    field: &'static str,
    raw: Option<&str>,
) -> Result<ConcurrencyValue, DatabaseConcurrencyError> {
    let Some(raw) = raw else {
        return Ok(ConcurrencyValue::default());
    };
    let invalid = || DatabaseConcurrencyError::InvalidStoredValue { field };
    match serde_json::from_str::<Value>(raw).map_err(|_| invalid())? {
        Value::String(text) if text == "auto" => Ok(ConcurrencyValue::Automatic(text)),
        // A float or an integer beyond i64 has no `as_i64` and is not a stored count.
        Value::Number(number) => match number.as_i64() {
            Some(value) if value < 1 => Err(DatabaseConcurrencyError::NonPositiveValue { field }),
            Some(value) => u32::try_from(value)
                .map(ConcurrencyValue::Explicit)
                .map_err(|_| invalid()),
            None => Err(invalid()),
        },
        _ => Err(invalid()),
    }
}

/// The shared resolver's input from the three common stored keys.
pub fn to_config(
    stored: &StoredKeys,
) -> Result<DatabaseConcurrencyConfig, DatabaseConcurrencyError> {
    Ok(DatabaseConcurrencyConfig {
        pool_max_size: parse_stored(
            "database_concurrency.pool_max_size",
            stored.pool_max_size.as_deref(),
        )?,
        executor_max_workers: parse_stored(
            "database_concurrency.executor_max_workers",
            stored.executor_max_workers.as_deref(),
        )?,
        coverage_max_concurrency: parse_stored(
            "database_concurrency.coverage_max_concurrency",
            stored.coverage_max_concurrency.as_deref(),
        )?,
        native_pool_share: Some(parse_native_pool_share(
            stored.native_pool_share.as_deref(),
        )?),
        native_pool_max_size: parse_stored(
            NATIVE_POOL_MAX_SIZE_KEY,
            stored.native_pool_max_size.as_deref(),
        )?,
    })
}

fn parse_native_pool_share(raw: Option<&str>) -> Result<u32, DatabaseConcurrencyError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_POOL_SHARE);
    };
    let invalid = || DatabaseConcurrencyError::InvalidStoredValue {
        field: NATIVE_POOL_SHARE_KEY,
    };
    let Value::Number(_) = serde_json::from_str(raw).map_err(|_| invalid())? else {
        return Err(invalid());
    };
    let raw = raw.trim_ascii();
    // Check the integer spelling so negative values larger than i64 still hit the floor.
    if raw
        .strip_prefix('-')
        .is_some_and(|digits| digits.bytes().all(|digit| digit.is_ascii_digit()))
    {
        return Err(DatabaseConcurrencyError::NativePoolShareBelowMinimum);
    }
    let share = raw.parse::<u32>().map_err(|_| invalid())?;
    if share < MINIMUM_SHARE {
        return Err(DatabaseConcurrencyError::NativePoolShareBelowMinimum);
    }
    Ok(share)
}

/// Resolves the stored keys against the hub's capacity and splits the native budget.
pub fn resolve_pool_budget(
    stored: &StoredKeys,
    capacity: &PostgresCapacity,
    cpu_count: u32,
) -> Result<PoolBudget, DatabaseConcurrencyError> {
    let config = to_config(stored)?;
    let share = config.native_pool_share.unwrap_or(DEFAULT_POOL_SHARE);
    let resolution = resolve_database_concurrency(&config, capacity, cpu_count)?;
    let ceiling = NATIVE_POOL_COUNT.saturating_mul(share);
    let native_budget = resolution.native_pool_budget;
    Ok(PoolBudget {
        resolution,
        native_budget,
        share,
        degraded: (native_budget < ceiling).then_some("database_pool"),
    })
}

pub(super) fn resolve_native_pools(
    serve: &ConcurrencyValue,
    share: u32,
    available: u32,
) -> Result<(u32, u32, NativeControlPools), DatabaseConcurrencyError> {
    if share < MINIMUM_SHARE {
        return Err(DatabaseConcurrencyError::NativePoolShareBelowMinimum);
    }
    let budget = available.min(share.saturating_mul(NATIVE_POOL_COUNT));
    let explicit = matches!(serve, ConcurrencyValue::Explicit(_));
    let minimum_controls = (NATIVE_POOL_COUNT - 1) * MINIMUM_SHARE;
    let split = budget >= NATIVE_POOL_COUNT * MINIMUM_SHARE;
    let serve_limit = if split {
        budget - minimum_controls
    } else {
        budget
    };
    let requested = configured_or_auto(NATIVE_POOL_MAX_SIZE_KEY, serve, MINIMUM_SHARE)?;
    if explicit && requested < MINIMUM_SHARE {
        return Err(DatabaseConcurrencyError::NativeServeBelowMinimum { size: requested });
    }
    if explicit && requested > serve_limit {
        return Err(DatabaseConcurrencyError::NativeServeExceedsBudget {
            size: requested,
            available: serve_limit,
        });
    }
    if !split {
        let serve_size = if explicit {
            requested
        } else if budget >= MINIMUM_SHARE {
            budget
        } else {
            0
        };
        return Ok((budget, serve_size, NativeControlPools::default()));
    }

    // Retention can hold two active checkouts. Terminal control operations use one at a time.
    let control_budget = budget - requested;
    let terminal = share.min(4).min(control_budget / (NATIVE_POOL_COUNT - 1));
    let active = share.min(control_budget - 2 * terminal);
    let controls = NativeControlPools {
        active,
        terminal_writes: terminal,
        terminal_authority: terminal,
    };
    let serve_size = if explicit {
        requested
    } else {
        budget - active - 2 * terminal
    };
    Ok((budget, serve_size, controls))
}

#[cfg(test)]
mod tests;
