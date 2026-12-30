use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gobby_daemon::front_door::tls::{fingerprint, uncovered_names};
use reqwest::Url;
#[cfg(test)]
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, rustls};

// The pre-fix test baseline uses the same trust-anchor behavior as the client.
#[cfg(test)]
pub(super) struct ApprovedLeaf;

#[cfg(test)]
impl ApprovedLeaf {
    pub(super) fn new(certificate: CertificateDer<'static>) -> Result<Arc<WebPkiServerVerifier>> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate)?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Ok(WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build()?)
    }
}

pub(super) async fn approved_pin(
    hub: &Url,
    expected: Option<&str>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let host = hub
        .host_str()
        .context("hub must name a host")?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = hub
        .port_or_known_default()
        .context("hub must name a TLS port")?;
    if expected.is_none() && !io::stdin().is_terminal() {
        bail!("pass --fingerprint to enroll without a terminal");
    }
    let certificate = tokio::time::timeout(timeout, peer_certificate(host, port))
        .await
        .context("timed out connecting to the hub certificate endpoint")??;
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    let encoded = STANDARD.encode(certificate);
    for line in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).context("invalid certificate encoding")?);
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    let actual = fingerprint(pem.as_bytes())?;
    println!("Hub certificate fingerprint: {actual}");
    if let Some(expected) = expected {
        ensure!(
            actual.eq_ignore_ascii_case(expected.trim()),
            "hub certificate fingerprint does not match --fingerprint"
        );
    } else {
        eprint!("Trust this certificate? [y/N] ");
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        ensure!(
            matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "hub certificate was not trusted"
        );
    }
    ensure!(
        uncovered_names(pem.as_bytes(), &[host.to_owned()])?.is_empty(),
        "the hub certificate does not cover {host}; the password was not sent. Use a hub URL named in the certificate SANs."
    );
    Ok(pem.into_bytes())
}

async fn peer_certificate(host: &str, port: u16) -> Result<CertificateDer<'static>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = CertificateDiscovery(provider.signature_verification_algorithms);
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned()).context("invalid TLS hub host")?;
    let socket = TcpStream::connect((host, port))
        .await
        .context("cannot reach the hub certificate endpoint")?;
    // This connection only obtains the peer certificate. No application data
    // or credentials are written before a separately pinned connection.
    let connection = TlsConnector::from(Arc::new(config))
        .connect(name, socket)
        .await
        .context("cannot read the hub certificate")?;
    connection
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first().cloned())
        .context("the hub did not present a certificate")
}

#[derive(Debug)]
struct CertificateDiscovery(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for CertificateDiscovery {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}
