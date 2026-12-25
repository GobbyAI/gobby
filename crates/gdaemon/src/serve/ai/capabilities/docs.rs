//! Public, credential-free documentation reads for the provider catalog.

use std::{sync::Arc, time::Duration};

use gobby_ai::host::{HostRequest, HostTimeouts, TransportError};
use gobby_core::route_family::BoxFut;
use hyper::http::{HeaderMap, Method, Uri, header::LOCATION};
use hyper_rustls::ConfigBuilderExt;
use tokio_rustls::rustls::{ClientConfig, crypto::ring};

use crate::ai_transport::{AiHttpTransport, Destination, PeerScope, SystemResolver};

const DOCUMENTS: &[&str] = &[
    "https://platform.claude.com/docs/en/about-claude/models/overview.md",
    "https://code.claude.com/docs/en/model-config.md",
    "https://platform.claude.com/docs/en/build-with-claude/effort.md",
    "https://docs.factory.ai/models.md",
];
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 4;

pub(super) type FetchText =
    Arc<dyn Fn(String) -> BoxFut<'static, Result<String, TransportError>> + Send + Sync>;

pub(super) fn fetcher() -> anyhow::Result<FetchText> {
    let tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_webpki_roots()
        .with_no_client_auth();
    let destinations: Vec<_> = DOCUMENTS
        .iter()
        .map(|url| {
            Destination::new(url, PeerScope::Public)
                .ok_or_else(|| anyhow::anyhow!("Capability documentation grant is invalid"))
        })
        .collect::<Result<_, _>>()?;
    let transport = Arc::new(AiHttpTransport::new(
        destinations,
        Arc::new(SystemResolver),
        tls,
        MAX_DOCUMENT_BYTES,
    ));
    Ok(Arc::new(move |url| {
        let transport = Arc::clone(&transport);
        Box::pin(async move {
            if !DOCUMENTS.contains(&url.as_str()) {
                return Err(unavailable());
            }
            let mut url = url;
            for _ in 0..=MAX_REDIRECTS {
                let reply = transport
                    .send(HostRequest {
                        method: Method::GET,
                        url: url.clone(),
                        headers: HeaderMap::new(),
                        body: Default::default(),
                        timeouts: HostTimeouts {
                            connect: TIMEOUT,
                            read: TIMEOUT,
                        },
                    })
                    .await?;
                if reply.status.is_success() {
                    return std::str::from_utf8(&reply.body)
                        .map(str::to_owned)
                        .map_err(|_| unavailable());
                }
                if !matches!(reply.status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                    break;
                }
                url = reply
                    .headers
                    .get(LOCATION)
                    .and_then(|location| location.to_str().ok())
                    .and_then(|location| same_origin_redirect(&url, location))
                    .ok_or_else(unavailable)?;
            }
            Err(unavailable())
        })
    }))
}

fn same_origin_redirect(url: &str, location: &str) -> Option<String> {
    let current: Uri = url.parse().ok()?;
    let expected = current.authority()?;
    let next: Uri = if location.starts_with("//") {
        format!("https:{location}").parse().ok()?
    } else if location.contains("://") {
        location.parse().ok()?
    } else {
        let parent = current
            .path()
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        let path = if location.starts_with('/') {
            location.to_owned()
        } else if location.starts_with('?') {
            format!("{}{location}", current.path())
        } else {
            format!("{parent}/{location}")
        };
        Uri::builder()
            .scheme("https")
            .authority(expected.clone())
            .path_and_query(path)
            .build()
            .ok()?
    };
    (next.scheme_str() == Some("https") && next.authority() == Some(expected))
        .then(|| next.to_string())
}

fn unavailable() -> TransportError {
    TransportError::Other("Capability documentation unavailable".into())
}

#[cfg(test)]
mod tests {
    use super::same_origin_redirect;

    #[test]
    fn provider_document_redirect_stays_on_its_granted_origin() {
        let base = "https://docs.factory.ai/catalog/current.md";
        assert_eq!(
            same_origin_redirect(base, "latest.md").as_deref(),
            Some("https://docs.factory.ai/catalog/latest.md")
        );
        assert!(same_origin_redirect(base, "https://platform.claude.com/latest.md").is_none());
        assert!(same_origin_redirect(base, "//127.0.0.1/private").is_none());
        assert!(same_origin_redirect(base, "http://docs.factory.ai/latest.md").is_none());
    }
}
