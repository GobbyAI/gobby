//! HTTP transport for pinned Whisper artifacts.

use std::io;

use bytes::Bytes;
use reqwest::{Client, Response, StatusCode, Url, header::HeaderMap, redirect, retry};

use super::artifact::{ArtifactRequest, admit_metadata_redirect, metadata_url};

/// Clients for the metadata and byte legs of a pinned artifact request.
pub struct ArtifactClients {
    metadata: Client,
    bytes: Client,
}

impl ArtifactClients {
    /// Prepare the clients without making a request.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            metadata: no_follow_client()?,
            bytes: no_follow_client()?,
        })
    }

    /// Request pinned metadata and then the admitted artifact body.
    pub async fn fetch(&self, request: ArtifactRequest<'_>) -> io::Result<ArtifactBody> {
        let url = metadata_url(request).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Whisper artifact is not pinned",
            )
        })?;
        let metadata = self.send_metadata(url).await?;
        let url = Self::byte_url(request, metadata.status(), metadata.headers())?;
        self.send_bytes(url).await.map(ArtifactBody)
    }

    async fn send_metadata(&self, url: Url) -> io::Result<Response> {
        self.metadata
            .head(url)
            .send()
            .await
            .map_err(|error| transport_error(&error, "Whisper metadata request failed"))
    }

    async fn send_bytes(&self, url: Url) -> io::Result<Response> {
        let response = self
            .bytes
            .get(url)
            .send()
            .await
            .map_err(|error| transport_error(&error, "Whisper artifact request failed"))?;
        if response.status() != StatusCode::OK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Whisper byte response must be HTTP 200",
            ));
        }
        Ok(response)
    }

    fn byte_url(
        request: ArtifactRequest<'_>,
        status: StatusCode,
        headers: &HeaderMap,
    ) -> io::Result<Url> {
        admit_metadata_redirect(request, status, headers).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Whisper metadata was refused")
        })
    }
}

/// Stream of admitted bytes, still subject to digest verification before publication.
pub struct ArtifactBody(Response);

impl ArtifactBody {
    /// Read the next chunk without exposing the signed locator in errors.
    pub async fn chunk(&mut self) -> io::Result<Option<Bytes>> {
        self.0
            .chunk()
            .await
            .map_err(|error| transport_error(&error, "Whisper artifact body read failed"))
    }
}

fn no_follow_client() -> io::Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .build()
        .map_err(|error| transport_error(&error, "Whisper artifact client setup failed"))
}

fn transport_error(error: &reqwest::Error, message: &'static str) -> io::Error {
    let kind = if error.is_timeout() {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, message)
}

#[cfg(test)]
mod tests;
