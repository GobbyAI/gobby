//! What the chat probes and gdaemon's external MCP client trust: what Python's HTTP library
//! trusts, accepted only when both rustls and the strict OpenSSL verifier of Python's `ssl`
//! module accept it.

use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use openssl::error::ErrorStack;
use openssl::ssl::SslFiletype;
use openssl::stack::Stack;
use openssl::x509::store::{X509Lookup, X509StoreBuilder};
use openssl::x509::verify::{X509CheckFlags, X509VerifyFlags, X509VerifyParam};
use openssl::x509::{X509, X509PurposeId, X509StoreContext};
use reqwest::ClientBuilder;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, WebPkiSupportedAlgorithms, ring};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, OtherError, RootCertStore,
    SignatureScheme,
};

use super::Failure;

/// The security level of Python's default context, which libssl gives the chain check.
const AUTH_LEVEL: i32 = 2;

/// Where Python's HTTP library reads the certificates it trusts.
#[derive(Debug)]
enum Source {
    /// `SSL_CERT_FILE`, which OpenSSL reads whole.
    File(PathBuf),
    /// `SSL_CERT_DIR`, the directories that OpenSSL's lookup searches by subject hash.
    Directories(OsString),
}

/// Trusts what Python's HTTP library trusts: the certificates in `SSL_CERT_FILE` when it is
/// set, else the ones OpenSSL's lookup can find in the `SSL_CERT_DIR` directories, else the
/// bundled roots. Both are read from this process's environment, as the proxy is. A
/// certificate from either variable is trusted only as far as Python's strict OpenSSL
/// verifier trusts it too.
pub fn trusted(builder: ClientBuilder) -> Result<ClientBuilder, Failure> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let (source, anchors) = if let Some(file) = set("SSL_CERT_FILE") {
        let file = PathBuf::from(file);
        let pem = std::fs::read(&file)
            .map_err(|error| format!("Cannot read SSL_CERT_FILE {}: {error}", file.display()))?;
        let anchors = CertificateDer::pem_slice_iter(&pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                format!("Cannot load certificates from {}: {error}", file.display())
            })?;
        (Source::File(file), anchors)
    } else if let Some(directories) = set("SSL_CERT_DIR") {
        let anchors = std::env::split_paths(&directories)
            .flat_map(|directory| hashed(&directory))
            .collect();
        (Source::Directories(directories), anchors)
    } else {
        return Ok(builder);
    };
    let built = |error: &dyn fmt::Display| format!("builder error: {error}");
    let provider = Arc::new(ring::default_provider());
    let mut roots = RootCertStore::empty();
    for anchor in anchors {
        roots.add(anchor).map_err(|error| built(&error))?;
    }
    // With no anchor every certificate is refused as unknown, as rustls's own verifier
    // refuses it, though its builder will not take an empty store.
    let webpki = if roots.is_empty() {
        None
    } else {
        let builder =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone());
        Some(builder.build().map_err(|error| built(&error))?)
    };
    let verifier = Strict {
        webpki,
        algorithms: provider.signature_verification_algorithms,
        source,
    };
    // What reqwest itself would set: every TLS version, SNI and HTTP/1.1 only.
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|error| built(&error))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(builder.use_preconfigured_tls(config))
}

/// The certificates that OpenSSL's directory lookup (`crypto/x509/by_dir.c`) can find in
/// `directory`. For each subject hash that names a file there, it reads `<hash>.0`,
/// `<hash>.1`, ... up to the first file that is missing or holds no certificate, and finds
/// only the certificates whose subject has that hash. A directory that cannot be listed
/// holds none.
fn hashed(directory: &Path) -> Vec<CertificateDer<'static>> {
    let hashes: BTreeSet<String> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(subject_hash)
                .map(str::to_owned)
        })
        .collect();
    let mut certificates = Vec::new();
    for hash in hashes {
        for index in 0_u32.. {
            let Some(found) = std::fs::read(directory.join(format!("{hash}.{index}")))
                .ok()
                .and_then(|pem| X509::stack_from_pem(&pem).ok())
                .filter(|found| !found.is_empty())
            else {
                break;
            };
            certificates.extend(
                found
                    .iter()
                    .filter(|certificate| {
                        format!("{:08x}", certificate.subject_name_hash()) == hash
                    })
                    .filter_map(|certificate| certificate.to_der().ok())
                    .map(CertificateDer::from),
            );
        }
    }
    certificates
}

/// The subject hash in `name`, when it is one with a sequence number, as `c_rehash` names
/// files.
fn subject_hash(name: &str) -> Option<&str> {
    let (hash, number) = name.split_once('.')?;
    let named = hash.len() == 8
        && hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit());
    named.then_some(hash)
}

/// Accepts a server's certificate only when rustls's verifier accepts it and so does
/// OpenSSL's, set up as Python's default context sets it.
#[derive(Debug)]
struct Strict {
    /// Absent when no certificate is trusted.
    webpki: Option<Arc<WebPkiServerVerifier>>,
    algorithms: WebPkiSupportedAlgorithms,
    source: Source,
}

impl ServerCertVerifier for Strict {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(webpki) = &self.webpki else {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ));
        };
        let verified = webpki.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        strict_openssl(&self.source, end_entity, intermediates, server_name).map_err(
            |refusal| {
                rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(
                    refusal,
                ))))
            },
        )?;
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(message, certificate, signed, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(message, certificate, signed, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Why OpenSSL refused a server's certificate, or could not judge it.
#[derive(Debug)]
struct Refusal(String);

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "OpenSSL refused the certificate: {}", self.0)
    }
}

impl Error for Refusal {}

impl From<ErrorStack> for Refusal {
    fn from(error: ErrorStack) -> Self {
        Self(error.to_string())
    }
}

/// Verifies the chain as Python's default context does: a store that loads `source` the
/// way OpenSSL loads it for Python, the strict flags, the TLS server purpose and the
/// server's identity. Anything it cannot judge is refused.
fn strict_openssl(
    source: &Source,
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    server_name: &ServerName<'_>,
) -> Result<(), Refusal> {
    let mut store = X509StoreBuilder::new()?;
    match source {
        Source::File(file) => store
            .add_lookup(X509Lookup::file())?
            .load_cert_file(file, SslFiletype::PEM)?,
        Source::Directories(directories) => {
            // OpenSSL splits the list itself, as it does Python's `capath`.
            let directories = directories
                .to_str()
                .ok_or_else(|| Refusal("SSL_CERT_DIR is not UTF-8".to_owned()))?;
            store
                .add_lookup(X509Lookup::hash_dir())?
                .add_dir(directories, SslFiletype::PEM)?;
        }
    }
    let mut param = X509VerifyParam::new()?;
    param.set_flags(
        X509VerifyFlags::X509_STRICT
            | X509VerifyFlags::TRUSTED_FIRST
            | X509VerifyFlags::PARTIAL_CHAIN,
    )?;
    param.set_purpose(X509PurposeId::SSL_SERVER)?;
    param.set_hostflags(X509CheckFlags::NO_PARTIAL_WILDCARDS);
    param.set_auth_level(AUTH_LEVEL);
    match server_name {
        ServerName::IpAddress(address) => param.set_ip(IpAddr::from(*address))?,
        ServerName::DnsName(name) => param.set_host(name.as_ref())?,
        _ => {
            return Err(Refusal(
                "the server name is neither a host nor an address".to_owned(),
            ));
        }
    }
    store.set_param(&param)?;
    let store = store.build();
    let leaf = X509::from_der(end_entity)?;
    let mut chain = Stack::new()?;
    for intermediate in intermediates {
        chain.push(X509::from_der(intermediate)?)?;
    }
    let mut context = X509StoreContext::new()?;
    let refused = context.init(&store, &leaf, &chain, |context| {
        Ok((!context.verify_cert()?).then(|| context.error().error_string()))
    })?;
    refused.map_or(Ok(()), |reason| Err(Refusal(reason.to_owned())))
}
