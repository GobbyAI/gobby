use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

pub type Resolution<'a> = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>;

pub trait Resolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> Resolution<'a>;
}

pub struct WebhookTransport<'a> {
    pub resolver: &'a dyn Resolver,
}

pub struct WebhookRequest<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    pub allow_private_addresses: bool,
    pub max_response_bytes: usize,
    pub max_attempts: usize,
    pub attempt_timeout: Duration,
    pub total_timeout: Duration,
    pub retry_delay: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WebhookResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WebhookError {
    #[error("webhook transport unavailable")]
    Unavailable,
    #[error("webhook target address refused")]
    AddressRefused,
    #[error("webhook method refused")]
    MethodRefused,
    #[error("webhook header refused")]
    HeaderRefused,
    #[error("webhook response too large")]
    ResponseTooLarge,
    #[error("webhook delivery failed")]
    DeliveryFailed,
}

impl WebhookTransport<'_> {
    pub async fn execute(
        &self,
        _request: WebhookRequest<'_>,
    ) -> Result<WebhookResponse, WebhookError> {
        Err(WebhookError::Unavailable)
    }
}
