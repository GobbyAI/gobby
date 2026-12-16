//! HTTP transport for pinned Whisper artifacts.

use std::io;

use reqwest::Response;
#[cfg(test)]
use reqwest::{StatusCode, Url, header::HeaderMap};

use super::artifact::ArtifactRequest;

/// Clients for the metadata and byte legs of a pinned artifact request.
pub struct ArtifactClients;

impl ArtifactClients {
    /// Prepare the clients without making a request.
    pub fn new() -> io::Result<Self> {
        Ok(Self)
    }

    /// Request metadata and then the admitted artifact response.
    pub async fn fetch(&self, _request: ArtifactRequest<'_>) -> io::Result<Response> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(test)]
    async fn send_metadata(&self, _url: Url) -> io::Result<Response> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(test)]
    async fn send_bytes(&self, _url: Url) -> io::Result<Response> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(test)]
    fn byte_url(
        _request: ArtifactRequest<'_>,
        _status: StatusCode,
        _headers: &HeaderMap,
    ) -> io::Result<Url> {
        Err(io::ErrorKind::InvalidData.into())
    }
}

#[cfg(test)]
mod tests;
