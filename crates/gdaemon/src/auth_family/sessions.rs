//! The `auth_sessions` rows behind the `gobby_session` cookie: created at login, checked by
//! status, read by the keys routes and removed at logout.
//!
//! A port of `AuthStore` (`src/gobby/storage/auth.py:14-96`). A row stores the sha256 hex of
//! its token, never the token.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::Pool;

/// A session's lifetime without remember-me (`SESSION_DURATION`).
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// A session's lifetime with remember-me (`REMEMBER_ME_DURATION`).
pub const REMEMBER_ME_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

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
    ///
    /// # Errors
    ///
    /// A `user_id` that is not a UUID, or a statement that fails.
    pub async fn create(&self, user_id: &str, remember_me: bool) -> anyhow::Result<NewSession> {
        let _ = (&self.pool, user_id, remember_me);
        unimplemented!("auth sessions are not created yet")
    }

    /// `AuthStore.validate_session`: whether `token` names a live row. An expired row is
    /// deleted.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn validate(&self, token: &str) -> anyhow::Result<bool> {
        let _ = (&self.pool, token);
        unimplemented!("auth sessions are not validated yet")
    }

    /// `AuthStore.session_user_id`: the user of the live row `token` names. Nothing is
    /// deleted.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn session_user_id(&self, token: &str) -> anyhow::Result<Option<String>> {
        let _ = (&self.pool, token);
        unimplemented!("auth session users are not read yet")
    }

    /// `AuthStore.delete_session`: remove the row `token` names, whatever its expiry, and
    /// say whether one was removed.
    ///
    /// # Errors
    ///
    /// A statement that fails.
    pub async fn delete(&self, token: &str) -> anyhow::Result<bool> {
        let _ = (&self.pool, token);
        unimplemented!("auth sessions are not deleted yet")
    }
}
