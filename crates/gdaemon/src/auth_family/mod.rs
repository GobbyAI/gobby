//! The `/api/auth/` routes and what they share: password verification and the login
//! limiter.

pub mod limiter;
pub mod password;

#[cfg(test)]
mod tests;
