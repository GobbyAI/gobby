//! The predecessor write fence both daemons run before a lease-scoped write.
//!
//! The contract lives in `assets/write_fence.json`. The Python worker keeps its own copy of
//! the texts, and a Python test holds the copy equal to the file. A guarded transaction opens
//! in READ COMMITTED, whatever the connection defaults to, then runs the contract's two
//! commands in order: the shared transaction lock on the deployment's terminal fence, then the
//! epoch read. The read is its own statement, so it takes a snapshot after the lock was
//! granted. Both results are checked before any business SQL, and the shared lock is held until
//! COMMIT or ROLLBACK. A successor with the same deployment token rotates the epoch when it
//! takes the lease, before its gate. The gate's exclusive lock then waits for the transaction or
//! terminates it, and a transaction that starts after the rotation reads the new epoch and
//! refuses.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::deployment::deployment_advisory_key;

/// The contract both lanes read, byte for byte.
pub const CONTRACT: &str = include_str!("../assets/write_fence.json");

/// The contract's commands, with Python's `%s` placeholders rewritten to `$1`.
#[derive(Debug, PartialEq, Eq)]
pub struct Prelude {
    /// The advisory-key purpose the fence key derives from.
    pub purpose: String,
    /// Command 1: the shared transaction lock on the fence key.
    pub lock: String,
    /// Command 2: the deployment's current epoch.
    pub epoch: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Contract {
    purpose: String,
    lock: String,
    epoch: String,
}

/// The one rewrite from the contract's text to a native statement: each `%s` becomes `$1`.
/// Every contract statement takes exactly one parameter.
pub fn positional(statement: &str) -> String {
    statement.replace("%s", "$1")
}

/// The production prelude, parsed once from [`CONTRACT`].
pub fn prelude() -> &'static Prelude {
    static PRELUDE: OnceLock<Prelude> = OnceLock::new();
    PRELUDE.get_or_init(|| {
        let contract: Contract =
            serde_json::from_str(CONTRACT).expect("assets/write_fence.json is valid");
        Prelude {
            purpose: contract.purpose,
            lock: positional(&contract.lock),
            epoch: positional(&contract.epoch),
        }
    })
}

/// The authority one guarded transaction is bound to: the deployment's fence key and token,
/// and the epoch its lease held when it was bound. Never read back from the database.
/// Equality names the authority only, so a lost fence still equals its unmarked twin.
#[derive(Clone, Debug)]
pub struct WriteFence {
    key: i64,
    token: String,
    epoch: i64,
    /// Set once the lease behind this fence is lost; shared by clones and never reset.
    lost: Arc<AtomicBool>,
}

impl PartialEq for WriteFence {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.epoch == other.epoch && self.token == other.token
    }
}

impl Eq for WriteFence {}

impl WriteFence {
    /// The fence of `token`'s deployment at `epoch`.
    pub fn new(token: &str, epoch: i64) -> Self {
        Self {
            key: deployment_advisory_key(&prelude().purpose, token),
            token: token.to_owned(),
            epoch,
            lost: Arc::default(),
        }
    }

    /// The shared lock's key: the deployment's terminal fence.
    pub fn key(&self) -> i64 {
        self.key
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn epoch(&self) -> i64 {
        self.epoch
    }

    /// Records that the lease behind this fence was lost, for every clone of it.
    pub fn mark_lost(&self) {
        self.lost.store(true, Ordering::Release);
    }

    /// Whether the lease behind this fence was lost.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Refuses once the lease is lost, and unless the epoch read after the lock is this fence's.
    pub fn check(&self, found: Option<i64>) -> Result<(), StaleAuthority> {
        if self.is_lost() {
            Err(StaleAuthority::revoked())
        } else if found == Some(self.epoch) {
            Ok(())
        } else {
            Err(StaleAuthority {
                expected: Some(self.epoch),
                found,
            })
        }
    }

    /// The fence a parent handed down through [`EPOCH_ENV`] and [`TOKEN_ENV`]. `Ok(None)` when
    /// neither is set; a half-set or malformed pair is an error, so a fenced child never runs
    /// unfenced by mistake.
    pub fn from_env(read: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        match (read(EPOCH_ENV), read(TOKEN_ENV)) {
            (None, None) => Ok(None),
            (Some(epoch), Some(token)) if !token.is_empty() => epoch
                .parse()
                .map(|epoch| Some(Self::new(&token, epoch)))
                .map_err(|_| format!("{EPOCH_ENV} is not an epoch: {epoch:?}")),
            _ => Err(format!("{EPOCH_ENV} and {TOKEN_ENV} must be set together")),
        }
    }
}

/// The environment variables that hand a lease's fence to a child process.
pub const EPOCH_ENV: &str = "GOBBY_WRITE_FENCE_EPOCH";
pub const TOKEN_ENV: &str = "GOBBY_WRITE_FENCE_TOKEN";

/// The deployment's epoch moved past the authority a write was bound to, its row is gone, or
/// the write's authority was revoked. Never a transient or pool-unavailable failure: retrying
/// cannot succeed under the same authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "stale deployment authority: the write was bound to epoch {expected:?}, the hub holds {found:?}"
)]
pub struct StaleAuthority {
    /// The bound epoch; `None` when the authority was revoked before the write began.
    pub expected: Option<i64>,
    /// The epoch read after the lock; `None` when no row was read.
    pub found: Option<i64>,
}

impl StaleAuthority {
    /// A write attempted after its authority was revoked; no statement was sent.
    pub fn revoked() -> Self {
        Self {
            expected: None,
            found: None,
        }
    }
}

/// The sync client's guarded transaction, for processes outside the pool (the sweep child).
#[cfg(feature = "postgres")]
pub mod sync {
    use super::{StaleAuthority, WriteFence, prelude};

    #[derive(Debug, thiserror::Error)]
    pub enum GuardedError {
        #[error(transparent)]
        Stale(#[from] StaleAuthority),
        #[error("PostgreSQL statement failed")]
        Server(#[from] postgres::Error),
    }

    /// Opens a READ COMMITTED transaction, runs the prelude, then `f`; commits on `Ok`. Any
    /// error rolls the transaction back when it drops, which releases the shared lock.
    pub fn transaction<T>(
        client: &mut postgres::Client,
        fence: &WriteFence,
        f: impl FnOnce(&mut postgres::Transaction<'_>) -> Result<T, postgres::Error>,
    ) -> Result<T, GuardedError> {
        let mut transaction = begin(client, fence)?;
        let value = f(&mut transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    /// Start a guarded transaction for callers that already own their commit
    /// and rollback paths. The shared lock lives exactly as long as the transaction.
    pub fn begin<'a>(
        client: &'a mut postgres::Client,
        fence: &WriteFence,
    ) -> Result<postgres::Transaction<'a>, GuardedError> {
        let mut transaction = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::ReadCommitted)
            .start()?;
        guard(&mut transaction, fence)?;
        Ok(transaction)
    }

    /// Acquire the deployment lock in a READ COMMITTED transaction before taking row locks.
    /// Keep external work and replacement computation outside the fenced transaction.
    pub fn guard(
        transaction: &mut postgres::Transaction<'_>,
        fence: &WriteFence,
    ) -> Result<(), GuardedError> {
        let prelude = prelude();
        transaction.query_one(prelude.lock.as_str(), &[&fence.key()])?;
        let found = transaction
            .query_opt(prelude.epoch.as_str(), &[&fence.token()])?
            .map(|row| row.try_get::<_, i64>(0))
            .transpose()?;
        fence.check(found)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::{TERMINAL_FENCE_PURPOSE, terminal_fence_key};

    /// A deployment no hub case uses.
    const DEPLOYMENT: &str = "0123456789abcdef";

    #[test]
    fn production_prelude_comes_from_the_contract_file() {
        let file = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/write_fence.json"),
        )
        .expect("the contract file is readable");
        assert_eq!(CONTRACT, file, "the compiled contract is the file");
        let contract: serde_json::Value = serde_json::from_str(&file).expect("valid JSON");
        let text = |name: &str| contract[name].as_str().expect(name).to_owned();
        assert_eq!(
            prelude(),
            &Prelude {
                purpose: text("purpose"),
                lock: positional(&text("lock")),
                epoch: positional(&text("epoch")),
            }
        );
        assert_eq!(
            prelude().lock,
            "SELECT pg_advisory_xact_lock_shared($1)",
            "the lock is the contract's shared transaction lock"
        );
    }

    #[test]
    fn fence_key_is_the_terminal_fence() {
        assert_eq!(prelude().purpose, TERMINAL_FENCE_PURPOSE);
        let fence = WriteFence::new(DEPLOYMENT, 7);
        assert_eq!(fence.key(), terminal_fence_key(DEPLOYMENT));
    }

    #[test]
    fn only_the_bound_epoch_passes() {
        let fence = WriteFence::new(DEPLOYMENT, 7);
        assert_eq!(fence.check(Some(7)), Ok(()));
        for found in [Some(8), Some(6), None] {
            assert_eq!(
                fence.check(found),
                Err(StaleAuthority {
                    expected: Some(7),
                    found
                }),
                "{found:?} refuses"
            );
        }
    }

    /// The sync guarded transaction is READ COMMITTED whatever the session defaults to.
    #[cfg(feature = "postgres")]
    #[test]
    fn sync_guarded_transaction_is_read_committed() -> anyhow::Result<()> {
        let url = match gobby_test_support::hub_guard::database_url_with_env(&|name| {
            std::env::var(name).ok()
        }) {
            Ok(url) => url,
            Err(gobby_test_support::hub_guard::DbUrlError::Unset) => return Ok(()),
            Err(error) => panic!("{error}"),
        };
        let mut client = postgres::Client::connect(&url, postgres::NoTls)?;
        client.batch_execute(&format!(
            "SET default_transaction_isolation = 'repeatable read'; \
             CREATE TEMP TABLE deployment_runtime (deployment_token text, fencing_epoch bigint); \
             INSERT INTO deployment_runtime VALUES ('{DEPLOYMENT}', 7)"
        ))?;

        let isolation: String =
            sync::transaction(&mut client, &WriteFence::new(DEPLOYMENT, 7), |txn| {
                txn.query_one("SELECT current_setting('transaction_isolation')", &[])?
                    .try_get(0)
            })?;

        assert_eq!(isolation, "read committed");
        Ok(())
    }

    #[test]
    fn child_fence_env_is_all_or_nothing() {
        fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect();
            move |name| {
                pairs
                    .iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.clone())
            }
        }
        let deployment = DEPLOYMENT;
        assert_eq!(WriteFence::from_env(&env(&[])), Ok(None));
        assert_eq!(
            WriteFence::from_env(&env(&[(EPOCH_ENV, "4"), (TOKEN_ENV, deployment)])),
            Ok(Some(WriteFence::new(deployment, 4)))
        );
        for pairs in [
            &[(EPOCH_ENV, "4")][..],
            &[(TOKEN_ENV, deployment)][..],
            &[(EPOCH_ENV, "four"), (TOKEN_ENV, deployment)][..],
            &[(EPOCH_ENV, "4"), (TOKEN_ENV, "")][..],
        ] {
            assert!(WriteFence::from_env(&env(pairs)).is_err(), "{pairs:?}");
        }
    }
}
