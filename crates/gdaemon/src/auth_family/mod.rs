//! The `/api/auth/` routes and what they share: password verification, the login
//! limiter, request bodies and the `auth_sessions` store.

pub mod body;
pub mod bootstrap;
pub mod keys;
pub mod limiter;
pub mod liveness;
pub mod login;
pub mod password;
pub mod sessions;
pub mod sign_in;
pub mod status;

use std::marker::PhantomData;

use axum::Router;
use gobby_core::route_family::RouteFamily;

use crate::front_door::FrontDoorState;
use limiter::{MonotonicClock, SystemClock};
use password::{Argon2idKdf, PasswordKdf};

/// The auth routes as one route family, verifying passwords with `K` and timing failed logins
/// and pending sign-in links on `C`.
pub struct AuthFamily<K = Argon2idKdf, C = SystemClock> {
    parts: PhantomData<(K, C)>,
}

impl AuthFamily {
    /// The family over Argon2id and the system's monotonic clock.
    pub const fn new() -> Self {
        Self { parts: PhantomData }
    }
}

impl Default for AuthFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, C> AuthFamily<K, C> {
    /// The family over `kdf` and `clock`.
    pub fn with(_kdf: K, _clock: C) -> Self {
        Self { parts: PhantomData }
    }
}

impl<K, C> RouteFamily<FrontDoorState> for AuthFamily<K, C>
where
    K: PasswordKdf + Clone + Send + Sync + 'static,
    C: MonotonicClock + Clone + 'static,
{
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }
}

#[cfg(test)]
mod tests;
