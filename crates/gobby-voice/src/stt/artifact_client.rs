//! HTTP transport for pinned Whisper artifacts.

use std::io;

use bytes::Bytes;
#[cfg(unix)]
use reqwest::header::LOCATION;
use reqwest::{Client, Response, StatusCode, Url, header::HeaderMap, redirect, retry};

#[cfg(unix)]
use super::artifact::{ARTIFACT_BYTE_HOST, PinnedArtifact};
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

    #[cfg(unix)]
    pub(crate) async fn fetch_speech(&self, pin: &PinnedArtifact) -> io::Result<ArtifactBody> {
        let url = Url::parse(&format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            pin.repository, pin.revision, pin.filename
        ))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid speech artifact pin"))?;
        self.fetch_speech_body(url, |url| {
            url.scheme() == "https"
                && url.port_or_known_default() == Some(443)
                && matches!(url.host_str(), Some("huggingface.co" | ARTIFACT_BYTE_HOST))
        })
        .await
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn fetch_loopback_speech(
        &self,
        origin: &Url,
        pin: &PinnedArtifact,
    ) -> io::Result<ArtifactBody> {
        let url = origin
            .join(pin.filename)
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        self.fetch_speech_body(url, |url| {
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.origin() == origin.origin()
        })
        .await
    }

    #[cfg(unix)]
    async fn fetch_speech_body(
        &self,
        mut url: Url,
        admit: impl Fn(&Url) -> bool,
    ) -> io::Result<ArtifactBody> {
        let refused = || io::Error::new(io::ErrorKind::InvalidData, "speech artifact URL refused");
        for _ in 0..4 {
            if !admit(&url) || !url.username().is_empty() || url.password().is_some() {
                return Err(refused());
            }
            let response = self
                .bytes
                .get(url.clone())
                .send()
                .await
                .map_err(|error| transport_error(&error, "speech artifact request failed"))?;
            if response.status() == StatusCode::OK {
                return Ok(ArtifactBody(response));
            }
            if !response.status().is_redirection() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid speech artifact response",
                ));
            }
            let mut locations = response.headers().get_all(LOCATION).iter();
            let location = locations
                .next()
                .filter(|_| locations.next().is_none())
                .and_then(|value| value.to_str().ok())
                .ok_or_else(refused)?;
            url = url.join(location).map_err(|_| refused())?;
        }
        Err(refused())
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
            .map_err(|error| transport_error(&error, "artifact body read failed"))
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
