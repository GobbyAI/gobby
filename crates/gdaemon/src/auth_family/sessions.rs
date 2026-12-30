//! The `auth_sessions` rows behind the `gobby_session` cookie: created at login, checked by
//! status, read by the keys routes and removed at logout.
//!
//! A port of `AuthStore` (`src/gobby/storage/auth.py:14-96`). A row stores the sha256 hex of
//! its token, never the token. Expiry is judged on this process's clock, as Python judges
//! it with `utc_now()`.
//!
//! No statement here has a time bound. Python's hub bounds one only under an active operation
//! deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), and no caller of `AuthStore`
//! opens one.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::{Pool, TransactionError};
use rand::RngCore;
use rand::rngs::OsRng;
use uuid::Uuid;

use crate::front_door::admission::cookie::token_hash;
use gobby_core::session_ref::python_uuid;

/// A session's lifetime without remember-me (`SESSION_DURATION`).
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// A session's lifetime with remember-me (`REMEMBER_ME_DURATION`).
pub const REMEMBER_ME_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

fn session_ttl(remember_me: bool) -> Duration {
    if remember_me {
        REMEMBER_ME_TTL
    } else {
        SESSION_TTL
    }
}

/// A session just created: the token for the cookie and when its row expires.
#[derive(Clone, Debug)]
pub struct NewSession {
    pub token: String,
    pub expires_at: SystemTime,
}

/// `auth_sessions` through the hub pool.
pub struct AuthSessions {
    pool: Arc<Pool>,
}

impl AuthSessions {
    /// The sessions store reading and writing through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// `AuthStore.create_session`: insert a row for `user_id`, then remove expired rows.
    /// The two statements commit separately, as Python's do.
    ///
    /// # Errors
    ///
    /// A `user_id` that is not a UUID, or a statement that fails.
    pub async fn create(&self, user_id: &str, remember_me: bool) -> anyhow::Result<NewSession> {
        self.insert(user_id, remember_me, session_ttl(remember_me), None)
            .await?
            .context("session insert returned no row")
    }

    /// Issue a password login session only while the verified hash is current.
    pub(crate) async fn create_verified(
        &self,
        user_id: &str,
        verified_hash: &str,
        remember_me: bool,
    ) -> anyhow::Result<Option<NewSession>> {
        self.insert(
            user_id,
            remember_me,
            session_ttl(remember_me),
            Some(verified_hash),
        )
        .await
    }

    /// `AuthStore.create_session` with its `duration`: as [`Self::create`], for a session that
    /// lasts `ttl` and is not remembered.
    ///
    /// # Errors
    ///
    /// A `user_id` that is not a UUID, or a statement that fails.
    pub async fn create_lasting(&self, user_id: &str, ttl: Duration) -> anyhow::Result<NewSession> {
        self.insert(user_id, false, ttl, None)
            .await?
            .context("session insert returned no row")
    }

    async fn insert(
        &self,
        user_id: &str,
        remember_me: bool,
        ttl: Duration,
        verified_hash: Option<&str>,
    ) -> anyhow::Result<Option<NewSession>> {
        // `os.urandom(32).hex()`.
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let token: String = raw.iter().map(|byte| format!("{byte:02x}")).collect();
        let id = Uuid::new_v4().to_string();
        // `str(uuid.UUID(user_id.strip()))`, before any statement.
        let user =
            python_uuid(py_strip(user_id)).context("badly formed hexadecimal UUID string")?;
        // The column keeps microseconds, so the returned expiry is the stored one.
        let expires_at = whole_micros(SystemTime::now() + ttl)?;
        let hash = token_hash(&token);
        let inserted = self.pool
            .transaction(None, async |txn| {
                if let Some(verified_hash) = verified_hash {
                    // The user row lock serializes issuance with password replacement.
                    txn.execute(
                        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me) \
                         SELECT $1::text::uuid, users.id, $3, $4, $5 FROM users \
                         WHERE users.id = $2::text::uuid AND users.password_hash = $6 \
                         FOR SHARE OF users",
                        &[&id, &user, &hash, &expires_at, &remember_me, &verified_hash],
                    ).await
                } else {
                    txn.execute(
                        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me) \
                         VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $5)",
                        &[&id, &user, &hash, &expires_at, &remember_me],
                    ).await
                }
            })
            .await?;
        if inserted == 0 {
            return Ok(None);
        }
        // `_cleanup_expired` commits separately from the insert.
        let now = SystemTime::now();
        self.pool
            .transaction(None, async |txn| {
                txn.execute("DELETE FROM auth_sessions WHERE expires_at < $1", &[&now])
                    .await
            })
            .await?;
        Ok(Some(NewSession { token, expires_at }))
    }

    /// `AuthStore.validate_session`: whether `token` names a live row. An expired row is
    /// deleted.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn validate(&self, token: &str) -> anyhow::Result<bool> {
        if token.is_empty() {
            return Ok(false);
        }
        let Some((_, expires_at)) = self.row(token).await? else {
            return Ok(false);
        };
        if SystemTime::now() > expires_at {
            if let Err(error) = self.delete(token).await
                && !matches!(
                    error.downcast_ref::<TransactionError>(),
                    Some(TransactionError::Stale(_))
                )
            {
                return Err(error);
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// `AuthStore.session_user_id`: the user of the live row `token` names. Nothing is
    /// deleted.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn session_user_id(&self, token: &str) -> anyhow::Result<Option<String>> {
        if token.is_empty() {
            return Ok(None);
        }
        Ok(self
            .row(token)
            .await?
            .filter(|(_, expires_at)| SystemTime::now() <= *expires_at)
            .map(|(user_id, _)| user_id))
    }

    /// The id of the row `token` names, whatever its expiry.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn row_id(&self, token: &str) -> anyhow::Result<Option<String>> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT id::text FROM auth_sessions WHERE token_hash = $1",
                &[&token_hash(token)],
            )
            .await?;
        Ok(row.map(|row| row.try_get(0)).transpose()?)
    }

    /// `AuthStore.delete_session`: remove the row `token` names, whatever its expiry, and
    /// say whether one was removed.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn delete(&self, token: &str) -> anyhow::Result<bool> {
        let hash = token_hash(token);
        let removed = self
            .pool
            .transaction(None, async |txn| {
                txn.execute("DELETE FROM auth_sessions WHERE token_hash = $1", &[&hash])
                    .await
            })
            .await?;
        Ok(removed > 0)
    }

    /// The user and expiry of the row `token` names.
    async fn row(&self, token: &str) -> anyhow::Result<Option<(String, SystemTime)>> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT user_id::text, expires_at FROM auth_sessions WHERE token_hash = $1",
                &[&token_hash(token)],
            )
            .await?;
        row.map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .transpose()
    }
}

/// `time` cut to whole microseconds, as a Python `datetime` holds it.
pub(super) fn whole_micros(time: SystemTime) -> anyhow::Result<SystemTime> {
    let since = time.duration_since(UNIX_EPOCH)?;
    let micros = u64::try_from(since.as_micros())?;
    Ok(UNIX_EPOCH + Duration::from_micros(micros))
}
