//! RED-only stand-in for the absent OAuth entry point. The integration target alone uses it.

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use reqwest::dns::Resolve;
use reqwest::{Client, Request, Response, Url};
use uuid::Uuid;

pub struct OAuthService;

pub struct OAuthTarget;

impl OAuthTarget {
    pub fn new(_: Uuid, _: Uuid, _: Url) -> Self {
        Self
    }

    pub fn validate_discovered_endpoint(&self, _: &Url, _: &[IpAddr]) -> Result<(), OAuthError> {
        Err(OAuthError::Unavailable)
    }

    pub async fn pinned_http(&self, _: &Url, _: Arc<dyn Resolve>) -> Result<Client, OAuthError> {
        Err(OAuthError::Unavailable)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum OAuthError {
    Unavailable,
    AuthorizationRequired,
    Callback,
    CallbackExpired,
    ConsentDenied,
    DisallowedEndpoint,
    Protocol,
    RateLimited,
    StaleLease,
}

impl OAuthService {
    pub fn new(_: Arc<Pool>, _: PathBuf, _: WriteFence) -> Self {
        Self
    }

    pub async fn login<F, Fut>(&self, _: &OAuthTarget, _: Duration, _: F) -> Result<(), OAuthError>
    where
        F: FnOnce(Url) -> Fut,
        Fut: Future<Output = io::Result<()>>,
    {
        Err(OAuthError::Unavailable)
    }

    pub async fn refresh_due(&self, _: &OAuthTarget, _: f64) -> Result<bool, OAuthError> {
        Err(OAuthError::Unavailable)
    }

    pub async fn send(&self, _: &OAuthTarget, _: Request) -> Result<Response, OAuthError> {
        Err(OAuthError::Unavailable)
    }
}
