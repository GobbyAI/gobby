//! Verified IMAP transport and bounded mailbox commands.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_imap::imap_proto::{AttributeValue, Response, Status};
use async_imap::{Authenticator, Client, Session};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{
    ClientConfig, RootCertStore, crypto::ring::default_provider, pki_types::ServerName,
};

use super::imap_wire::{Guard, PayloadBudget};
use super::inbound::PollState;
use crate::adapter::AdapterError;

/// Match the SMTP deadline and bound a complete IMAP operation, including framing.
pub(super) const IMAP_OPERATION_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct Imap {
    host: String,
    port: u16,
    server_name: ServerName<'static>,
    connector: TlsConnector,
    pub(super) state: Mutex<PollState>,
    pub(super) operation: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    plaintext_loopback: bool,
}

trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}

type ImapSession = Session<Guard<Box<dyn Transport>>>;

pub(super) struct MailboxSession {
    session: ImapSession,
    budget: Arc<PayloadBudget>,
}

pub(super) enum Fetch {
    Complete(Vec<u8>),
    Rejected(&'static str),
}

impl<R> fmt::Debug for Guard<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Guarded IMAP transport")
    }
}

impl Imap {
    pub(super) fn configured(settings: &Map<String, Value>) -> Result<Option<Self>, AdapterError> {
        let Some(host) = settings.get("imap_host") else {
            if settings.contains_key("imap_port") {
                return Err(invalid_host());
            }
            return Ok(None);
        };
        let host = host
            .as_str()
            .filter(|host| !host.is_empty() && !host.chars().any(char::is_control))
            .ok_or_else(invalid_host)?;
        let server_name = ServerName::try_from(host.to_owned()).map_err(|_| invalid_host())?;
        let port = settings.get("imap_port").map_or(Ok(993), |value| {
            value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|&port| port != 0)
                .ok_or_else(|| AdapterError::Config("invalid email IMAP port".into()))
        })?;
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Ok(Some(Self {
            host: host.to_owned(),
            port,
            server_name,
            connector: connector(roots)?,
            state: Mutex::default(),
            operation: Arc::default(),
            #[cfg(test)]
            plaintext_loopback: false,
        }))
    }

    #[cfg(test)]
    pub(super) fn use_test_transport(
        &mut self,
        roots: Option<RootCertStore>,
    ) -> Result<(), AdapterError> {
        assert!(
            self.host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        );
        match roots {
            Some(roots) => self.connector = connector(roots)?,
            None => self.plaintext_loopback = true,
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) async fn open(
        &self,
        username: &str,
        secret: &str,
        oauth: bool,
        payload_cap: usize,
        check_generation: impl FnOnce() -> Result<(), AdapterError>,
    ) -> Result<MailboxSession, AdapterError> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(|_| AdapterError::Transient("email IMAP connection failed".into()))?;
        let stream = self.secure(tcp).await?;
        let budget = PayloadBudget::new(payload_cap);
        let mut client = Client::new(Guard::new(stream, budget.clone()));
        let greeting = client.read_response().await.map_err(|_| protocol_error())?;
        if !greeting.as_ref().is_some_and(|greeting| {
            matches!(
                greeting.parsed(),
                Response::Data {
                    status: Status::Ok,
                    ..
                }
            )
        }) {
            return Err(protocol_error());
        }
        check_generation()?;
        let session = if oauth {
            client
                .authenticate(
                    "XOAUTH2",
                    Bearer(Some(format!(
                        "user={username}\x01auth=Bearer {secret}\x01\x01"
                    ))),
                )
                .await
        } else {
            client.login(username, secret).await
        }
        .map_err(|(error, _)| match error {
            async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_) => {
                AdapterError::Config("email IMAP authentication refused".into())
            }
            _ => protocol_error(),
        })?;
        Ok(MailboxSession { session, budget })
    }

    async fn secure(&self, tcp: TcpStream) -> Result<Box<dyn Transport>, AdapterError> {
        #[cfg(test)]
        if self.plaintext_loopback {
            return Ok(Box::new(tcp));
        }
        let stream = self
            .connector
            .connect(self.server_name.clone(), tcp)
            .await
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::InvalidData {
                    AdapterError::Config("email IMAP TLS verification failed".into())
                } else {
                    AdapterError::Transient("email IMAP TLS handshake failed".into())
                }
            })?;
        Ok(Box::new(stream))
    }
}

impl MailboxSession {
    pub(super) async fn select(&mut self) -> Result<u32, AdapterError> {
        self.session
            .select("INBOX")
            .await
            .map_err(|_| protocol_error())?
            .uid_validity
            .filter(|&value| value != 0)
            .ok_or_else(protocol_error)
    }

    pub(super) async fn unseen(&mut self) -> Result<Vec<u32>, AdapterError> {
        let mut uids: Vec<_> = self
            .session
            .uid_search("UNSEEN")
            .await
            .map_err(|_| protocol_error())?
            .into_iter()
            .filter(|&uid| uid != 0)
            .collect();
        uids.sort_unstable();
        Ok(uids)
    }

    pub(super) fn remaining(&self) -> usize {
        self.budget.remaining()
    }

    pub(super) fn framing_rejected(&self) -> bool {
        self.budget.rejected()
    }

    pub(super) async fn fetch(&mut self, uid: u32) -> Result<Fetch, AdapterError> {
        let remaining = self.remaining();
        self.budget.fetching(true);
        let result = self.read_fetch(uid, remaining).await;
        self.budget.fetching(false);
        result
    }

    async fn read_fetch(&mut self, uid: u32, remaining: usize) -> Result<Fetch, AdapterError> {
        let tag = self
            .session
            .run_command(format!(
                "UID FETCH {uid} (UID RFC822.SIZE BODY.PEEK[]<0.{remaining}>)"
            ))
            .await
            .map_err(|_| protocol_error())?;
        let mut fetched = None;
        while let Some(response) = self
            .session
            .read_response()
            .await
            .map_err(|_| protocol_error())?
        {
            match response.parsed() {
                Response::Fetch(_, attrs) => {
                    self.charge_fetch_bodies(response.borrow_owner(), attrs)?;
                    if attrs.iter().any(|attr| {
                        matches!(
                            attr,
                            AttributeValue::BodySection { .. } | AttributeValue::Rfc822Size(_)
                        )
                    }) {
                        fetched = Some(if fetched.is_some() {
                            Fetch::Rejected("inconsistent_fetch")
                        } else {
                            fetch_data(attrs, uid, remaining)
                        });
                    }
                }
                Response::Done {
                    tag: actual,
                    status: Status::Ok,
                    ..
                } if *actual == tag => {
                    return Ok(fetched.unwrap_or(Fetch::Rejected("incomplete_fetch")));
                }
                Response::Done { .. }
                | Response::Data {
                    status: Status::Bye,
                    ..
                } => {
                    return Err(protocol_error());
                }
                _ => {}
            }
        }
        Err(protocol_error())
    }

    fn charge_fetch_bodies(
        &self,
        raw: &[u8],
        attrs: &[AttributeValue<'_>],
    ) -> Result<(), AdapterError> {
        for attr in attrs {
            let bytes = match attr {
                AttributeValue::BodySection {
                    data: Some(bytes), ..
                }
                | AttributeValue::Rfc822(Some(bytes))
                | AttributeValue::Rfc822Header(Some(bytes))
                | AttributeValue::Rfc822Text(Some(bytes))
                    if !bytes.is_empty() =>
                {
                    bytes
                }
                _ => continue,
            };
            // imap-proto borrows nstring bytes from the frame. A literal follows
            // its declaration's CRLF, and the stream guard already debited it.
            let start = bytes.as_ptr().addr().checked_sub(raw.as_ptr().addr());
            match start
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| raw.get(i))
            {
                Some(b'\n') => {}
                Some(b'"') => self
                    .budget
                    .charge_quoted(bytes.len())
                    .map_err(|_| protocol_error())?,
                _ => return Err(protocol_error()),
            }
        }
        Ok(())
    }

    pub(super) async fn store_seen(&mut self, uids: &str) -> Result<(), AdapterError> {
        self.session
            .run_command_and_check_ok(format!("UID STORE {uids} +FLAGS.SILENT (\\Seen)"))
            .await
            .map_err(|error| match error {
                async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_) => {
                    AdapterError::Platform("email IMAP acknowledgement refused".into())
                }
                _ => protocol_error(),
            })
    }

    pub(super) async fn logout(mut self, deadline: Instant) {
        let _ = timeout_at(deadline, self.session.logout()).await;
    }
}

fn fetch_data(attrs: &[AttributeValue<'_>], uid: u32, cap: usize) -> Fetch {
    let mut found_uid = None;
    let mut size = None;
    let mut body = None;
    for attr in attrs {
        match attr {
            AttributeValue::Uid(value) if found_uid.is_none() => found_uid = Some(*value),
            AttributeValue::Rfc822Size(value) if size.is_none() => {
                size = usize::try_from(*value).ok()
            }
            AttributeValue::BodySection {
                section: None,
                index: Some(0),
                data: Some(bytes),
            } if body.is_none() => body = Some(bytes.as_ref()),
            AttributeValue::Uid(_)
            | AttributeValue::Rfc822Size(_)
            | AttributeValue::BodySection { .. } => {
                return Fetch::Rejected("inconsistent_fetch");
            }
            _ => {}
        }
    }
    match (found_uid, size, body) {
        (Some(found), Some(_), Some(_)) if found != uid => Fetch::Rejected("inconsistent_fetch"),
        (Some(_), Some(size), Some(_)) if size > cap => Fetch::Rejected("oversize"),
        (Some(_), Some(size), Some(body)) if size == body.len() => Fetch::Complete(body.to_vec()),
        _ => Fetch::Rejected("incomplete_fetch"),
    }
}

fn connector(roots: RootCertStore) -> Result<TlsConnector, AdapterError> {
    let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| AdapterError::Config("email IMAP TLS is unavailable".into()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn invalid_host() -> AdapterError {
    AdapterError::Config("invalid email IMAP host".into())
}

fn protocol_error() -> AdapterError {
    AdapterError::Transient("email IMAP response could not be completed".into())
}

struct Bearer(Option<String>);

impl Authenticator for Bearer {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        self.0.take().unwrap_or_default()
    }
}
