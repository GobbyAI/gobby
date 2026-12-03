//! The `/api/auth/` routes and what they share: password verification, the login
//! limiter, request bodies and the `auth_sessions` store.

pub mod body;
pub mod limiter;
pub mod login;
pub mod password;
pub mod sessions;

#[cfg(test)]
mod tests;
