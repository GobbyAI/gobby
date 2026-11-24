//! CORS for the requests the front door answers itself.
//!
//! Python's outermost `CORSMiddleware` (Starlette) answers preflights and decorates every
//! response the Python app produces. The front door answers a preflight itself only where
//! a native family owns the path for the requested method, and decorates only the
//! responses it makes itself: native handler responses and its own refusals. Responses the
//! backend produced already carry Python's headers and pass through untouched.
//!
//! The origin list and test mode are read once when the front door starts, because both are
//! restart-bound settings in Python.

/// The origins Python allows when `cors_origins` is not configured.
pub const DEFAULT_ORIGINS: [&str; 2] = ["http://localhost:*", "https://localhost:*"];

/// The CORS configuration the front door answers with.
#[derive(Clone, Debug, Default)]
pub struct CorsPolicy {}

impl CorsPolicy {
    /// The policy for the configured `cors_origins` and `test_mode`.
    pub fn from_config(_origins: &[String], _test_mode: bool) -> Self {
        Self {}
    }

    /// Whether `origin` is allowed, as Starlette's `is_allowed_origin` decides it.
    pub fn is_allowed_origin(&self, _origin: &str) -> bool {
        false
    }
}
