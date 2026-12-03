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

#[cfg(test)]
mod tests;
