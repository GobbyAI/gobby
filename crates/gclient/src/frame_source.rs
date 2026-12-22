//! Ordered terminal-frame transports used by workspace panes.

pub mod proxy;

#[cfg(unix)]
mod direct;

pub use direct::UnixSocketFrameSource;
pub(crate) use proxy::claim_writer_lease;
pub use proxy::ProxyFrameSource;

use std::collections::VecDeque;

use gobby_terminal::protocol::{ClientMessage, FramingError, ServerMessage};
use thiserror::Error;
use tokio::sync::oneshot;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachLocator {
    pub backend: String,
    pub frame_host_epoch: String,
    pub host_terminal_id: String,
    pub frame_socket_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Direct,
    Proxy,
}

/// Which transports a client run is willing to negotiate.
///
/// The daemon advertises a direct locator on every row whose frame host is
/// reachable, which on a single machine is always, so `Auto` never reaches the
/// proxy transport locally no matter where `--daemon-url` points. Remoteness,
/// not the flag, is what makes the host socket unreachable. These variants make
/// the choice explicit so either path can be exercised and diagnosed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameDelivery {
    /// Direct when the row offers a usable locator, proxy otherwise.
    #[default]
    Auto,
    /// Direct only: a pane that cannot attach directly is refused rather than
    /// silently downgraded, so a broken direct path stays visible.
    Direct,
    /// Proxy only: never attempt a direct attach.
    Proxy,
}

impl FrameDelivery {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "direct" => Some(Self::Direct),
            "proxy" => Some(Self::Proxy),
            _ => None,
        }
    }

    pub fn allows(self, transport: Transport) -> bool {
        if transport == Transport::Direct && !cfg!(unix) {
            return false;
        }
        match self {
            Self::Auto => true,
            Self::Direct => transport == Transport::Direct,
            Self::Proxy => transport == Transport::Proxy,
        }
    }
}

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("direct frame delivery is unavailable on this platform")]
    DirectUnavailable,
    #[error("frame host epoch changed from {expected} to {actual}")]
    HostEpochChanged { expected: String, actual: String },
    #[error("frame source reached end of stream")]
    Eof,
    #[error("frame source lagged")]
    Lag,
    #[error("frame source operation was cancelled")]
    Cancelled,
    #[error("attachment was finalized ({code}): {reason}")]
    Finalized { code: String, reason: String },
    /// The host answered `AttachTerminal` with a definitive refusal. The
    /// stream stays open, so the caller must not treat the reconnect as
    /// restored; it falls back to the daemon path (#23076).
    #[error("frame attach refused: {code}")]
    AttachRefused { code: String },
    #[error("frame I/O failed: {0}")]
    Io(String),
    #[error("frame protocol failed: {0}")]
    Protocol(String),
    #[error("frame source failed: {0}")]
    Other(String),
    /// The daemon refused a control request; the message is the toast the
    /// loop shows, so it carries no failure prefix.
    #[error("{0}")]
    Refused(String),
    /// A daemon request failed on the way to a frame source. The message is
    /// the daemon error's own sentence (which request timed out, that the
    /// daemon is away), shown as the toast as-is rather than behind a
    /// "frame protocol failed" prefix that names the wrong layer (#22544).
    #[error("{0}")]
    Daemon(String),
    /// The direct write channel is full: the host is not draining keystrokes
    /// as fast as they arrive, so this key is dropped and the pane says so.
    /// Typing must report a backlog, never block the render loop (#22573).
    #[error("terminal input backlog; key dropped")]
    Backpressure,
}

impl From<std::io::Error> for FrameError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<FramingError> for FrameError {
    fn from(error: FramingError) -> Self {
        match error {
            FramingError::Eof | FramingError::UnexpectedEof => Self::Eof,
            other => Self::Protocol(other.to_string()),
        }
    }
}

impl From<crate::daemon::DaemonError> for FrameError {
    fn from(error: crate::daemon::DaemonError) -> Self {
        Self::Daemon(error.to_string())
    }
}

#[allow(async_fn_in_trait)]
pub trait FrameSource {
    async fn send(&mut self, message: &ClientMessage) -> Result<(), FrameError>;
    /// Queue one host input verb -- `BindAttachment`, `Input` or `Paste` --
    /// or a `SetViewport` or `SetScrollOffset` without awaiting anything. Keys
    /// are typed and panes sized and scrolled on the render loop's thread, so
    /// this never waits on a socket, a
    /// daemon or a writer task (#22573).
    fn send_input(&mut self, message: &ClientMessage) -> Result<(), FrameError>;
    async fn recv(&mut self) -> Result<ServerMessage, FrameError>;
    fn transport(&self) -> Transport;
}

#[derive(Debug)]
pub struct ScriptedFrameSource {
    transport: Transport,
    welcome_epoch: String,
    sent: Vec<ClientMessage>,
    inbound: VecDeque<Result<ServerMessage, FrameError>>,
}

impl ScriptedFrameSource {
    pub fn new(transport: Transport) -> Self {
        Self {
            transport,
            welcome_epoch: "epoch".into(),
            sent: Vec::new(),
            inbound: VecDeque::new(),
        }
    }

    pub fn set_welcome_epoch(&mut self, epoch: impl Into<String>) {
        self.welcome_epoch = epoch.into();
    }

    pub fn connect(
        &mut self,
        locator: &AttachLocator,
        _cols: u16,
        _rows: u16,
    ) -> Result<String, FrameError> {
        if self.welcome_epoch != locator.frame_host_epoch {
            return Err(FrameError::HostEpochChanged {
                expected: locator.frame_host_epoch.clone(),
                actual: self.welcome_epoch.clone(),
            });
        }
        self.sent.push(ClientMessage::AttachTerminal {
            host_terminal_id: locator.host_terminal_id.clone(),
            reservation_id: None,
        });
        Ok(self.welcome_epoch.clone())
    }

    pub fn send(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        self.sent.push(message.clone());
        Ok(())
    }

    /// The next `recv` fails with `error` instead of yielding a message.
    pub fn queue_error(&mut self, error: FrameError) {
        self.inbound.push_back(Err(error));
    }

    pub fn queue(&mut self, message: ServerMessage) {
        self.inbound.push_back(Ok(message));
    }

    pub fn sent_attach(&self) -> bool {
        self.sent
            .iter()
            .any(|message| matches!(message, ClientMessage::AttachTerminal { .. }))
    }

    pub fn sent_messages(&self) -> &[ClientMessage] {
        &self.sent
    }

    pub fn sent_host_input(&self) -> bool {
        self.sent.iter().any(|message| {
            matches!(
                message,
                ClientMessage::Input { .. } | ClientMessage::Paste { .. }
            )
        })
    }

    pub fn sent_resize(&self) -> bool {
        false
    }

    pub fn sent_mouse_report(&self) -> bool {
        false
    }

    pub fn sent_tiocswinsz(&self) -> bool {
        false
    }

    pub fn last_client_message(&self) -> Option<ClientMessage> {
        self.sent.last().cloned()
    }
}

impl FrameSource for ScriptedFrameSource {
    async fn send(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        ScriptedFrameSource::send(self, message)
    }

    fn send_input(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        self.sent.push(message.clone());
        Ok(())
    }

    async fn recv(&mut self) -> Result<ServerMessage, FrameError> {
        self.inbound.pop_front().unwrap_or(Err(FrameError::Eof))
    }

    fn transport(&self) -> Transport {
        self.transport
    }
}

#[derive(Debug)]
pub enum PaneFrameSource {
    Direct(UnixSocketFrameSource),
    Proxy(ProxyFrameSource),
    Scripted(ScriptedFrameSource),
}

impl PaneFrameSource {
    /// Host-assigned stream identity from the completed direct handshake.
    pub fn host_attachment_id(&self) -> Option<u64> {
        match self {
            Self::Direct(source) => source.host_attachment_id(),
            _ => None,
        }
    }
    pub fn scripted(&self) -> Option<&ScriptedFrameSource> {
        match self {
            Self::Scripted(source) => Some(source),
            Self::Direct(_) | Self::Proxy(_) => None,
        }
    }

    pub fn scripted_mut(&mut self) -> Option<&mut ScriptedFrameSource> {
        match self {
            Self::Scripted(source) => Some(source),
            Self::Direct(_) | Self::Proxy(_) => None,
        }
    }

    /// The receipt of a direct source's last queued write; the other
    /// sources write nothing of their own.
    pub fn take_write_receipt(&mut self) -> Option<WriteReceipt> {
        match self {
            Self::Direct(source) => source.take_write_receipt(),
            Self::Proxy(_) | Self::Scripted(_) => None,
        }
    }
}

impl FrameSource for PaneFrameSource {
    async fn send(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        match self {
            Self::Direct(source) => FrameSource::send(source, message).await,
            Self::Proxy(source) => FrameSource::send(source, message).await,
            Self::Scripted(source) => FrameSource::send(source, message).await,
        }
    }

    fn send_input(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        match self {
            Self::Direct(source) => FrameSource::send_input(source, message),
            Self::Proxy(source) => FrameSource::send_input(source, message),
            Self::Scripted(source) => FrameSource::send_input(source, message),
        }
    }

    async fn recv(&mut self) -> Result<ServerMessage, FrameError> {
        match self {
            Self::Direct(source) => source.recv().await,
            Self::Proxy(source) => source.recv().await,
            Self::Scripted(source) => source.recv().await,
        }
    }

    fn transport(&self) -> Transport {
        match self {
            Self::Direct(source) => source.transport(),
            Self::Proxy(source) => source.transport(),
            Self::Scripted(source) => FrameSource::transport(source),
        }
    }
}

/// Resolves once a queued frame write reached the socket, or failed. It
/// proves a local flush only, never that the host read the bytes.
pub type WriteReceipt = oneshot::Receiver<Result<(), FrameError>>;

#[cfg(windows)]
mod direct {
    use std::path::Path;

    use super::WriteReceipt;
    use super::{AttachLocator, ClientMessage, FrameError, FrameSource, ServerMessage, Transport};

    /// Direct frame delivery requires a Unix gterm host.
    #[derive(Debug)]
    pub enum UnixSocketFrameSource {}

    impl UnixSocketFrameSource {
        pub async fn connect(
            _: &AttachLocator,
            _: impl Into<String>,
            _: u16,
            _: u16,
        ) -> Result<Self, FrameError> {
            Err(FrameError::DirectUnavailable)
        }

        pub async fn from_gobby_home(
            _: &Path,
            _: &AttachLocator,
            _: u16,
            _: u16,
        ) -> Result<Self, FrameError> {
            Err(FrameError::DirectUnavailable)
        }

        pub async fn from_env(_: &AttachLocator, _: u16, _: u16) -> Result<Self, FrameError> {
            Err(FrameError::DirectUnavailable)
        }

        pub fn host_attachment_id(&self) -> Option<u64> {
            match *self {}
        }

        pub fn take_write_receipt(&mut self) -> Option<WriteReceipt> {
            match *self {}
        }
    }

    impl FrameSource for UnixSocketFrameSource {
        async fn send(&mut self, _: &ClientMessage) -> Result<(), FrameError> {
            match *self {}
        }

        fn send_input(&mut self, _: &ClientMessage) -> Result<(), FrameError> {
            match *self {}
        }

        async fn recv(&mut self) -> Result<ServerMessage, FrameError> {
            match *self {}
        }

        fn transport(&self) -> Transport {
            match *self {}
        }
    }
}
