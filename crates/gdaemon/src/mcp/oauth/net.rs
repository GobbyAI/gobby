//! Endpoint policy for OAuth discovery and credential-bearing requests.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, Response, Url};
use serde::de::DeserializeOwned;

use super::{OAuthError, OAuthTarget};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const RESPONSE_LIMIT: usize = 256 * 1024;

pub(super) struct SystemDns;

impl Resolve for SystemDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

impl OAuthTarget {
    /// Apply the discovery egress policy to the addresses returned by one resolution.
    pub fn validate_discovered_endpoint(
        &self,
        endpoint: &Url,
        addresses: &[IpAddr],
    ) -> Result<(), OAuthError> {
        let endpoint_host = validate_url(endpoint)?;
        let resource_host = validate_url(&self.resource)?;
        let local = resource_host.is_local();
        if addresses.is_empty()
            || addresses.iter().any(|address| {
                let address = address.to_canonical();
                address.is_unspecified()
                    || address.is_multicast()
                    || match address {
                        IpAddr::V4(address) => address.is_link_local(),
                        IpAddr::V6(address) => address.is_unicast_link_local(),
                    }
                    || (endpoint_host.is_loopback() && !address.is_loopback())
                    || (!local && !public_address(address))
            })
        {
            return Err(OAuthError::DisallowedEndpoint);
        }
        Ok(())
    }

    /// Resolve once, check all answers, and pin the approved addresses for the actual dial.
    pub async fn pinned_http(
        &self,
        endpoint: &Url,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Client, OAuthError> {
        let endpoint_host = validate_url(endpoint)?;
        let port = endpoint
            .port_or_known_default()
            .ok_or(OAuthError::DisallowedEndpoint)?;
        let mut client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .dns_resolver2(Arc::clone(&resolver));
        match endpoint_host {
            Host::Address(ip) => self.validate_discovered_endpoint(endpoint, &[ip])?,
            Host::Name(host) => {
                let name = host
                    .parse::<Name>()
                    .map_err(|_| OAuthError::DisallowedEndpoint)?;
                let resolved = tokio::time::timeout(CONNECT_TIMEOUT, resolver.resolve(name))
                    .await
                    .map_err(|_| OAuthError::Network)?
                    .map_err(|_| OAuthError::Network)?;
                let addresses: Vec<_> = resolved.map(|item| item.ip()).collect();
                self.validate_discovered_endpoint(endpoint, &addresses)?;
                let sockets: Vec<_> = addresses
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                client = client.resolve_to_addrs(host, &sockets);
            }
        }
        client.build().map_err(|_| OAuthError::Network)
    }

    pub(super) async fn client(&self, endpoint: &Url) -> Result<Client, OAuthError> {
        self.pinned_http(endpoint, Arc::new(SystemDns)).await
    }
}

enum Host<'a> {
    Address(IpAddr),
    Name(&'a str),
}

impl Host<'_> {
    fn is_loopback(&self) -> bool {
        match self {
            Self::Address(ip) => ip.to_canonical().is_loopback(),
            Self::Name(host) => host.eq_ignore_ascii_case("localhost"),
        }
    }

    fn is_local(&self) -> bool {
        self.is_loopback()
            || match self {
                Self::Address(ip) => match ip.to_canonical() {
                    IpAddr::V4(ip) => ip.is_private(),
                    IpAddr::V6(ip) => ip.is_unique_local(),
                },
                Self::Name(_) => false,
            }
    }
}

fn validate_url(url: &Url) -> Result<Host<'_>, OAuthError> {
    let value = url.host_str().ok_or(OAuthError::DisallowedEndpoint)?;
    let address = value.trim_start_matches('[').trim_end_matches(']').parse();
    let host = address.map_or(Host::Name(value), Host::Address);
    let permitted_scheme = url.scheme() == "https" || url.scheme() == "http" && host.is_loopback();
    if !permitted_scheme
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(OAuthError::DisallowedEndpoint);
    }
    Ok(host)
}

fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [first, second, third, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || matches!(first, 0 | 224..=255)
        || first == 100 && (64..=127).contains(&second)
        || first == 192 && second == 0 && third == 0
        || first == 198 && matches!(second, 18 | 19)
        || ip == Ipv4Addr::new(168, 63, 129, 16))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    first & 0xe000 == 0x2000
        && first != 0x2002
        && (first != 0x2001 || (second >= 0x0200 && second != 0x0db8))
}

pub(super) fn url(value: &str) -> Result<Url, OAuthError> {
    let parsed = Url::parse(value).map_err(|_| OAuthError::DisallowedEndpoint)?;
    validate_url(&parsed)?;
    Ok(parsed)
}

pub(super) async fn json_body<T: DeserializeOwned>(
    mut response: Response,
) -> Result<T, OAuthError> {
    if response
        .content_length()
        .is_some_and(|length| length > RESPONSE_LIMIT as u64)
    {
        return Err(OAuthError::Protocol);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| OAuthError::Network)? {
        if chunk.len() > RESPONSE_LIMIT - body.len() {
            return Err(OAuthError::Protocol);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| OAuthError::Protocol)
}
