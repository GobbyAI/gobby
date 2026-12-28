//! Email adapter on the communications runtime seam.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::family::ConfigEpoch;
use lettre::Message;
use lettre::address::Envelope;
use lettre::message::Mailbox;
use lettre::transport::smtp::Error as SmtpError;
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::commands::{Data, Mail, Noop, Quit, Rcpt};
use lettre::transport::smtp::extension::{ClientId, Extension, MailBodyParameter, MailParameter};
use lettre::transport::smtp::response::{Response, Severity};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use crate::attachment_send::attachment_cap;
use crate::model::ChannelConfig;

mod imap;
mod imap_wire;
mod inbound;
mod mime;
mod oauth;

#[cfg(test)]
mod inbound_tests;
#[cfg(test)]
mod test_imap;

use imap::{IMAP_OPERATION_TIMEOUT, Imap};
pub(crate) use inbound::take_receipt;
use oauth::{EndpointPolicy, OAuth, resolve_secret};

const SMTP_TIMEOUT: Duration = Duration::from_secs(15);
const QUIT_TIMEOUT: Duration = Duration::from_secs(1);

/// A first reply uses the incoming RFC Message-ID as its thread.
pub fn first_reply_thread(message_id: &str) -> Option<String> {
    let id = inbound::valid_id(message_id)?;
    (!id.starts_with("imap:")).then(|| format!("<{id}>"))
}

/// Email over SMTP and IMAP. Each operation establishes an authenticated session.
pub struct EmailAdapter {
    config: watch::Receiver<ConfigEpoch>,
    /// Checked by [`Self::for_loopback`]; `None` in production.
    token_loopback: Option<SocketAddr>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    generation: u64,
    connection: Option<Arc<Connection>>,
}

struct Connection {
    sender: Mailbox,
    default_recipient: Option<String>,
    smtp: Option<Smtp>,
    imap: Option<Imap>,
    auth: Auth,
}

struct Smtp {
    host: String,
    port: u16,
    mode: SmtpMode,
}

enum Auth {
    Password(String),
    OAuth(Box<OAuth>),
}

enum SmtpMode {
    ImplicitTls(TlsParameters),
    StartTls(TlsParameters),
    Plaintext,
}

impl SmtpMode {
    fn configured(host: &str, port: u16, allow_plaintext: bool) -> Result<Self, AdapterError> {
        let tls_parameters = || {
            TlsParameters::new(host.to_owned())
                .map_err(|_| AdapterError::Config("invalid email SMTP host".into()))
        };
        match port {
            465 => Ok(Self::ImplicitTls(tls_parameters()?)),
            587 => Ok(Self::StartTls(tls_parameters()?)),
            _ if allow_plaintext => Ok(Self::Plaintext),
            _ => Err(AdapterError::Config(
                "email SMTP port requires plaintext opt-in".into(),
            )),
        }
    }
}

impl Connection {
    fn configured(
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
        endpoint_policy: EndpointPolicy,
        #[cfg(test)] test_port: Option<u16>,
    ) -> Result<Self, AdapterError> {
        let settings = &channel.config_json;
        let smtp = Smtp::configured(
            settings,
            #[cfg(test)]
            test_port,
        )?;
        let imap = Imap::configured(settings)?;
        if smtp.is_none() && imap.is_none() {
            return Err(AdapterError::Config(
                "email transport is not configured".into(),
            ));
        }
        let sender = settings
            .get("from_address")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::Config("invalid email sender".into()))?;
        mime::validate_header(sender)?;
        let sender = sender
            .parse::<Mailbox>()
            .map_err(|_| AdapterError::Config("invalid email sender".into()))?;
        let default_recipient = match mime::recipient_setting(settings, "default_recipient")? {
            Some(recipient) => Some(recipient),
            None => mime::recipient_setting(settings, "to_address")?,
        }
        .map(str::to_owned);
        let auth = match settings.get("auth_method").map(Value::as_str) {
            None | Some(Some("password")) => Auth::Password(resolve_secret(
                secrets,
                settings.get("password"),
                Some("EMAIL_PASSWORD"),
            )?),
            Some(Some("oauth2")) => Auth::OAuth(Box::new(OAuth::configured(
                settings,
                secrets,
                endpoint_policy,
            )?)),
            _ => {
                return Err(AdapterError::Config(
                    "invalid email authentication method".into(),
                ));
            }
        };
        Ok(Self {
            sender,
            default_recipient,
            smtp,
            imap,
            auth,
        })
    }

    async fn secret(&self) -> Result<String, AdapterError> {
        match &self.auth {
            Auth::Password(password) => Ok(password.clone()),
            Auth::OAuth(oauth) => oauth.token().await,
        }
    }

    fn uses_oauth(&self) -> bool {
        matches!(self.auth, Auth::OAuth(_))
    }
}

impl Smtp {
    fn configured(
        settings: &serde_json::Map<String, Value>,
        #[cfg(test)] test_port: Option<u16>,
    ) -> Result<Option<Self>, AdapterError> {
        let invalid_host = || AdapterError::Config("invalid email SMTP host".into());
        let Some(host) = settings.get("smtp_host") else {
            return if settings.contains_key("smtp_port") {
                Err(invalid_host())
            } else {
                Ok(None)
            };
        };
        let host = host
            .as_str()
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_whitespace))
            .ok_or_else(invalid_host)?;
        mime::validate_header(host)?;
        let port = match settings.get("smtp_port") {
            None => 587,
            Some(value) => value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|&port| port != 0)
                .ok_or_else(|| AdapterError::Config("invalid email SMTP port".into()))?,
        };
        let mode = SmtpMode::configured(
            host,
            port,
            settings.get("allow_plaintext_credentials") == Some(&Value::Bool(true)),
        )?;
        #[cfg(test)]
        let port = test_port.unwrap_or(port);
        Ok(Some(Self {
            host: host.to_owned(),
            port,
            mode,
        }))
    }

    async fn open(
        &self,
        credentials: &Credentials,
        oauth: bool,
    ) -> Result<AsyncSmtpConnection, SmtpError> {
        let hello = ClientId::default();
        let implicit_tls = match &self.mode {
            SmtpMode::ImplicitTls(parameters) => Some(parameters.clone()),
            _ => None,
        };
        let mut smtp = AsyncSmtpConnection::connect_tokio1(
            (self.host.as_str(), self.port),
            Some(SMTP_TIMEOUT),
            &hello,
            implicit_tls,
            None,
        )
        .await?;
        if let SmtpMode::StartTls(parameters) = &self.mode {
            smtp.starttls(parameters.clone(), &hello).await?;
        }
        let mechanisms: &[Mechanism] = if oauth {
            &[Mechanism::Xoauth2]
        } else {
            &[Mechanism::Plain, Mechanism::Login]
        };
        smtp.auth(mechanisms, credentials).await?;
        Ok(smtp)
    }
}

impl EmailAdapter {
    pub fn new(config: watch::Receiver<ConfigEpoch>) -> Self {
        Self {
            config,
            token_loopback: None,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Points an integration test's OAuth token exchange at a loopback server. The address
    /// comes only from this argument, never from channel settings.
    pub fn for_loopback(
        config: watch::Receiver<ConfigEpoch>,
        token: SocketAddr,
    ) -> Result<Self, AdapterError> {
        if !token.ip().is_loopback() {
            return Err(AdapterError::Config(
                "email token exchange address is not loopback".into(),
            ));
        }
        Ok(Self {
            token_loopback: Some(token),
            ..Self::new(config)
        })
    }

    fn invalidate(&self) -> u64 {
        let mut state = self.state.lock().expect("email state lock");
        state.generation = state.generation.wrapping_add(1);
        state.connection = None;
        state.generation
    }

    fn connection(&self) -> Result<(u64, Arc<Connection>), AdapterError> {
        let state = self.state.lock().expect("email state lock");
        let connection = state
            .connection
            .clone()
            .ok_or_else(|| AdapterError::Config("email is disconnected".into()))?;
        Ok((state.generation, connection))
    }

    fn check_generation(&self, generation: u64) -> Result<(), AdapterError> {
        let state = self.state.lock().expect("email state lock");
        verify_generation(&state, generation)
    }

    async fn connect_with(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
        endpoint_policy: EndpointPolicy,
        #[cfg(test)] test_port: Option<u16>,
    ) -> Result<(), AdapterError> {
        let generation = self.invalidate();
        let connection = Connection::configured(
            channel,
            secrets,
            endpoint_policy,
            #[cfg(test)]
            test_port,
        )?;
        self.probe_and_publish(generation, connection).await
    }

    async fn probe_and_publish(
        &self,
        generation: u64,
        connection: Connection,
    ) -> Result<(), AdapterError> {
        let secret = connection.secret().await?;
        self.check_generation(generation)?;
        let username = connection.sender.email.to_string();
        if let Some(smtp) = &connection.smtp {
            let credentials = Credentials::new(username.clone(), secret.clone());
            let deadline = Instant::now() + SMTP_TIMEOUT;
            let client = timeout_at(deadline, async {
                let mut client = smtp
                    .open(&credentials, connection.uses_oauth())
                    .await
                    .map_err(|error| smtp_failure(&error, true))?;
                let reply = client
                    .command(Noop)
                    .await
                    .map_err(|error| smtp_failure(&error, false))?;
                if !reply.has_code(250) {
                    return Err(AdapterError::Platform(
                        "invalid email SMTP probe response".into(),
                    ));
                }
                Ok(client)
            })
            .await
            .map_err(|_| smtp_timeout())??;
            quit_smtp(client, deadline).await;
        }
        if let Some(imap) = &connection.imap {
            self.check_generation(generation)?;
            let deadline = Instant::now() + IMAP_OPERATION_TIMEOUT;
            let session = timeout_at(
                deadline,
                imap.open(&username, &secret, connection.uses_oauth(), 0, || {
                    self.check_generation(generation)
                }),
            )
            .await
            .map_err(|_| AdapterError::Transient("email IMAP probe timed out".into()))??;
            session.logout(deadline).await;
        }
        let mut state = self.state.lock().expect("email state lock");
        verify_generation(&state, generation)?;
        state.connection = Some(Arc::new(connection));
        Ok(())
    }

    async fn submit(
        &self,
        generation: u64,
        connection: &Connection,
        id: String,
        message: Message,
    ) -> Result<Option<String>, AdapterError> {
        self.check_generation(generation)?;
        let transport = connection.smtp.as_ref().ok_or(AdapterError::Unsupported)?;
        let credentials = Credentials::new(
            connection.sender.email.to_string(),
            connection.secret().await?,
        );
        let envelope = message.envelope();
        let formatted = message.formatted();
        self.check_generation(generation)?;
        let deadline = Instant::now() + SMTP_TIMEOUT;
        let smtp = timeout_at(deadline, async {
            let mut smtp = transport
                .open(&credentials, connection.uses_oauth())
                .await
                .map_err(|error| smtp_failure(&error, false))?;
            send_data(&mut smtp, envelope, &formatted).await?;
            Ok::<_, AdapterError>(smtp)
        })
        .await
        .map_err(|_| smtp_timeout())??;
        quit_smtp(smtp, deadline).await;
        Ok(Some(id))
    }
}

async fn send_data(
    smtp: &mut AsyncSmtpConnection,
    envelope: &Envelope,
    message: &[u8],
) -> Result<(), AdapterError> {
    // The public lettre connection API exposes the DATA reply before QUIT. Its
    // partial-recipient setting is private, so submit the envelope using its typed commands.
    let mut parameters = Vec::new();
    if envelope
        .from()
        .into_iter()
        .chain(envelope.to())
        .any(|address| !AsRef::<str>::as_ref(address).is_ascii())
    {
        if !smtp.server_info().supports_feature(Extension::SmtpUtfEight) {
            return Err(AdapterError::Platform(
                "email SMTP server does not support SMTPUTF8".into(),
            ));
        }
        parameters.push(MailParameter::SmtpUtfEight);
    }
    if !message.is_ascii() {
        if !smtp.server_info().supports_feature(Extension::EightBitMime) {
            return Err(AdapterError::Platform(
                "email SMTP server does not support 8BITMIME".into(),
            ));
        }
        parameters.push(MailParameter::Body(MailBodyParameter::EightBitMime));
    }
    let reply = smtp
        .command(Mail::new(envelope.from().cloned(), parameters))
        .await;
    expect_smtp_reply(reply, Severity::PositiveCompletion)?;
    let mut accepted = false;
    let mut last_rejection = None;
    for recipient in envelope.to() {
        let reply = smtp.command(Rcpt::new(recipient.clone(), Vec::new())).await;
        match reply {
            Err(error) if error.is_transient() || error.is_permanent() => {
                last_rejection = Some(smtp_failure(&error, false));
            }
            reply => {
                expect_smtp_reply(reply, Severity::PositiveCompletion)?;
                accepted = true;
            }
        }
    }
    if !accepted {
        return Err(last_rejection
            .unwrap_or_else(|| AdapterError::Config("email has no recipients".into())));
    }
    expect_smtp_reply(smtp.command(Data).await, Severity::PositiveIntermediate)?;
    expect_smtp_reply(smtp.message(message).await, Severity::PositiveCompletion)
}

fn expect_smtp_reply(
    reply: Result<Response, SmtpError>,
    severity: Severity,
) -> Result<(), AdapterError> {
    let reply = reply.map_err(|error| smtp_failure(&error, false))?;
    if reply.code().severity != severity {
        return Err(AdapterError::Platform("invalid email SMTP reply".into()));
    }
    Ok(())
}

async fn quit_smtp(mut smtp: AsyncSmtpConnection, deadline: Instant) {
    // DATA acceptance stands even when the server never answers QUIT.
    let now = Instant::now();
    if now < deadline {
        let _ = timeout_at(deadline.min(now + QUIT_TIMEOUT), smtp.command(Quit)).await;
    }
}

fn verify_generation(state: &State, generation: u64) -> Result<(), AdapterError> {
    if state.generation != generation {
        return Err(AdapterError::Config("email connection changed".into()));
    }
    Ok(())
}

fn smtp_timeout() -> AdapterError {
    AdapterError::Transient("email SMTP operation timed out".into())
}

fn smtp_failure(error: &SmtpError, connecting: bool) -> AdapterError {
    let message = "email SMTP operation failed".into();
    if connecting && (error.is_permanent() || error.is_client()) {
        AdapterError::Config(message)
    } else if error.is_permanent() || error.is_response() {
        AdapterError::Platform(message)
    } else {
        AdapterError::Transient(message)
    }
}

impl ChannelAdapter for EmailAdapter {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        self.connection()
            .is_ok_and(|(_, connection)| connection.imap.is_some())
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(
            self.connect_with(
                channel,
                secrets,
                self.token_loopback
                    .map_or(EndpointPolicy::Https, EndpointPolicy::HttpsAtLoopback),
                #[cfg(test)]
                None,
            ),
        )
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async {
            self.invalidate();
            Ok(())
        })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        match delivery {
            // Keep inbound dormant until process logging excludes async_imap, including
            // bridged log records, independently of operator directives. Activation
            // requires an isolated TRACE check with synthetic credentials.
            InboundDelivery::Poll => Box::pin(self.poll_imap()),
            InboundDelivery::Pushed { .. } => Box::pin(async { Err(AdapterError::Unsupported) }),
        }
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(self.acknowledge_imap(stored))
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let (generation, connection) = self.connection()?;
            if connection.smtp.is_none() {
                return Err(AdapterError::Unsupported);
            }
            let (id, builder) = mime::envelope(&connection, message)?;
            let message = mime::body(builder, message)?;
            self.submit(generation, &connection, id, message).await
        })
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let (generation, connection) = self.connection()?;
            if connection.smtp.is_none() {
                return Err(AdapterError::Unsupported);
            }
            let (id, builder) = mime::envelope(&connection, message)?;
            let content_type = mime::attachment_type(attachment)?;
            let cap = attachment_cap(&self.config.borrow()).ok_or_else(|| {
                AdapterError::Config("email attachment byte limit is unavailable".into())
            })?;
            let bytes = mime::bounded_attachment(bytes, cap)?;
            let message = mime::with_attachment(builder, message, attachment, content_type, bytes)?;
            self.submit(generation, &connection, id, message).await
        })
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(self.fetch_imap_file(attachment, into, max_bytes))
    }
}

#[cfg(test)]
mod test_smtp;
#[cfg(test)]
mod tests;
