//! Unix socket carrier for direct terminal frames.

use super::{AttachLocator, FrameError, FrameSource, Transport, WriteReceipt};

use std::collections::VecDeque;
use std::path::Path;
use std::pin::Pin;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use gobby_core::local_token::{read_api_key, read_api_key_for_bootstrap};
use gobby_terminal::protocol::{
    read_message_async, write_message_async, ClientMessage, FramingError, RenderEncoding,
    ServerMessage, MAX_FRAME_SIZE, PROTOCOL_VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const DIRECT_FRAME_CAPACITY: usize = 256;
/// Host writes queued before a key is reported as backpressure. A fast typist
/// outruns a single socket write, and the old 16-slot channel could not absorb
/// even one burst (#22573).
const DIRECT_WRITE_CAPACITY: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
enum RetireReason {
    Eof,
    Lag,
    Cancelled,
    Io(String),
    Protocol(String),
}

impl RetireReason {
    fn into_error(self) -> FrameError {
        match self {
            Self::Eof => FrameError::Eof,
            Self::Lag => FrameError::Lag,
            Self::Cancelled => FrameError::Cancelled,
            Self::Io(detail) => FrameError::Io(detail),
            Self::Protocol(detail) => FrameError::Protocol(detail),
        }
    }
}

type Retired = Arc<Mutex<Option<RetireReason>>>;

struct WriteRequest {
    message: ClientMessage,
    done: oneshot::Sender<Result<(), FrameError>>,
}

struct SourceReadHalf {
    inner: OwnedReadHalf,
    #[cfg(test)]
    progress: Arc<AtomicUsize>,
}

impl AsyncRead for SourceReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        #[cfg(test)]
        let filled_before = buffer.filled().len();
        let outcome = Pin::new(&mut this.inner).poll_read(cx, buffer);
        #[cfg(test)]
        if matches!(outcome, Poll::Ready(Ok(()))) {
            this.progress
                .fetch_add(buffer.filled().len() - filled_before, Ordering::SeqCst);
        }
        outcome
    }
}

struct SourceWriteHalf {
    inner: OwnedWriteHalf,
    #[cfg(test)]
    progress: Arc<AtomicUsize>,
    #[cfg(test)]
    pause_after: Arc<AtomicUsize>,
}

impl AsyncWrite for SourceWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        #[cfg(test)]
        let bytes = {
            let progress = this.progress.load(Ordering::SeqCst);
            let pause_after = this.pause_after.load(Ordering::SeqCst);
            if progress >= pause_after {
                return Poll::Pending;
            }
            &bytes[..bytes.len().min(pause_after - progress)]
        };
        let outcome = Pin::new(&mut this.inner).poll_write(cx, bytes);
        #[cfg(test)]
        if let Poll::Ready(Ok(written)) = &outcome {
            this.progress.fetch_add(*written, Ordering::SeqCst);
        }
        outcome
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

pub struct UnixSocketFrameSource {
    host_attachment_id: Option<u64>,
    outbound: mpsc::Sender<WriteRequest>,
    /// The receipt of the last write `send_input` queued. The writer task
    /// flushes in order, so it covers every write before it.
    last_write: Option<WriteReceipt>,
    inbound: mpsc::Receiver<ServerMessage>,
    /// Messages read during the attach handshake, before the reader task owns
    /// the stream. They are delivered before any reader-task message so an
    /// early frame that raced the `Attached` reply is never dropped (#23076).
    pending: VecDeque<ServerMessage>,
    retired: Retired,
    shutdown: watch::Sender<bool>,
    _cleanup: JoinHandle<()>,
    #[cfg(test)]
    read_progress: Arc<AtomicUsize>,
    #[cfg(test)]
    write_progress: Arc<AtomicUsize>,
    #[cfg(test)]
    write_pause_after: Arc<AtomicUsize>,
}

impl std::fmt::Debug for UnixSocketFrameSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnixSocketFrameSource")
            .field("retired", &self.retired_reason())
            .finish_non_exhaustive()
    }
}

impl UnixSocketFrameSource {
    pub async fn connect(
        locator: &AttachLocator,
        local_token: impl Into<String>,
        cols: u16,
        rows: u16,
    ) -> Result<Self, FrameError> {
        let stream = timeout(
            CONNECT_TIMEOUT,
            UnixStream::connect(&locator.frame_socket_path),
        )
        .await
        .map_err(|_| FrameError::Io("frame socket connect timed out".into()))??;
        Self::connect_stream(stream, locator, local_token, cols, rows).await
    }

    #[doc(hidden)]
    pub async fn connect_stream(
        mut stream: UnixStream,
        locator: &AttachLocator,
        local_token: impl Into<String>,
        cols: u16,
        rows: u16,
    ) -> Result<Self, FrameError> {
        let hello = ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            encoding: RenderEncoding::SemanticFrame,
            local_token: local_token.into(),
            cols,
            rows,
        };
        timeout(CONNECT_TIMEOUT, write_message_async(&mut stream, &hello))
            .await
            .map_err(|_| FrameError::Io("frame hello timed out".into()))??;
        let welcome: ServerMessage = timeout(
            CONNECT_TIMEOUT,
            read_message_async(&mut stream, MAX_FRAME_SIZE),
        )
        .await
        .map_err(|_| FrameError::Io("frame welcome timed out".into()))??;
        let actual = match welcome {
            ServerMessage::Welcome { host_epoch } => host_epoch,
            other => {
                return Err(FrameError::Protocol(format!(
                    "expected Welcome, received {other:?}"
                )))
            }
        };
        if actual != locator.frame_host_epoch {
            return Err(FrameError::HostEpochChanged {
                expected: locator.frame_host_epoch.clone(),
                actual,
            });
        }
        let attach = ClientMessage::AttachTerminal {
            host_terminal_id: locator.host_terminal_id.clone(),
            reservation_id: None,
        };
        timeout(CONNECT_TIMEOUT, write_message_async(&mut stream, &attach))
            .await
            .map_err(|_| FrameError::Io("frame attach timed out".into()))??;
        // `AttachTerminal` is not complete when it is written. The host answers
        // `Attached` on success and `Error` on a refusal, and a live pane may
        // send its first frames right after. Read until `Attached` so a
        // refusal is never mistaken for a restored stream, and hand any frame
        // that raced the reply to the reader through `pending` (#23076).
        let mut pending = VecDeque::new();
        let host_attachment_id = loop {
            let message: ServerMessage = timeout(
                CONNECT_TIMEOUT,
                read_message_async(&mut stream, MAX_FRAME_SIZE),
            )
            .await
            .map_err(|_| FrameError::Io("frame attach reply timed out".into()))??;
            match message {
                // A native attach names the terminal it attached, so an
                // `Attached` naming a different terminal is not the same
                // terminal and is not a restore (#23076, §2.3 keeps the same
                // terminal and epoch).
                ServerMessage::Attached {
                    ref host_terminal_id,
                    ..
                } if !host_terminal_id.is_empty()
                    && !locator.host_terminal_id.is_empty()
                    && host_terminal_id != &locator.host_terminal_id =>
                {
                    return Err(FrameError::AttachRefused {
                        code: "host_terminal_changed".into(),
                    })
                }
                // The acknowledgement completes the handshake and is consumed
                // here; frames that raced it are already in `pending`.
                ServerMessage::Attached {
                    host_attachment_id, ..
                } => break host_attachment_id,
                ServerMessage::Error { code, .. } => {
                    return Err(FrameError::AttachRefused { code })
                }
                other => {
                    if pending.len() >= DIRECT_FRAME_CAPACITY {
                        return Err(FrameError::Protocol("attach reply never arrived".into()));
                    }
                    pending.push_back(other);
                }
            }
        };
        let mut source = Self::from_stream(stream, pending);
        source.host_attachment_id = Some(host_attachment_id);
        Ok(source)
    }

    /// Connects with the API key of this bootstrap file.
    pub async fn from_bootstrap(
        path: &Path,
        locator: &AttachLocator,
        cols: u16,
        rows: u16,
    ) -> Result<Self, FrameError> {
        let path = path.to_path_buf();
        let token = timeout(
            CONNECT_TIMEOUT,
            tokio::task::spawn_blocking(move || read_api_key_for_bootstrap(&path)),
        )
        .await
        .map_err(|_| FrameError::Io("local token read timed out".into()))?
        .map_err(|error| FrameError::Io(error.to_string()))?
        .map_err(|error| FrameError::Io(error.to_string()))?;
        Self::connect(locator, token.trim(), cols, rows).await
    }

    pub async fn from_env(
        locator: &AttachLocator,
        cols: u16,
        rows: u16,
    ) -> Result<Self, FrameError> {
        let token = timeout(CONNECT_TIMEOUT, tokio::task::spawn_blocking(read_api_key))
            .await
            .map_err(|_| FrameError::Io("local token read timed out".into()))?
            .map_err(|error| FrameError::Io(error.to_string()))?
            .map_err(|error| FrameError::Io(error.to_string()))?;
        Self::connect(locator, token.trim(), cols, rows).await
    }

    fn from_stream(stream: UnixStream, pending: VecDeque<ServerMessage>) -> Self {
        let (read_half, write_half) = stream.into_split();
        #[cfg(test)]
        let read_progress = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let write_progress = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let write_pause_after = Arc::new(AtomicUsize::new(usize::MAX));
        let read_half = SourceReadHalf {
            inner: read_half,
            #[cfg(test)]
            progress: Arc::clone(&read_progress),
        };
        let write_half = SourceWriteHalf {
            inner: write_half,
            #[cfg(test)]
            progress: Arc::clone(&write_progress),
            #[cfg(test)]
            pause_after: Arc::clone(&write_pause_after),
        };
        let (frame_tx, inbound) = mpsc::channel(DIRECT_FRAME_CAPACITY);
        let (write_tx, write_rx) = mpsc::channel(DIRECT_WRITE_CAPACITY);
        let retired = Arc::new(Mutex::new(None));
        let (shutdown, _) = watch::channel(false);
        let reader_shutdown = shutdown.subscribe();
        let writer_shutdown = shutdown.subscribe();
        let reader = tokio::spawn(run_reader(
            read_half,
            frame_tx,
            Arc::clone(&retired),
            shutdown.clone(),
            reader_shutdown,
        ));
        let writer = tokio::spawn(run_writer(
            write_half,
            write_rx,
            Arc::clone(&retired),
            shutdown.clone(),
            writer_shutdown,
        ));
        let cleanup = tokio::spawn(shutdown_socket(reader, writer));

        Self {
            outbound: write_tx,
            host_attachment_id: None,
            last_write: None,
            inbound,
            pending,
            retired,
            shutdown,
            _cleanup: cleanup,
            #[cfg(test)]
            read_progress,
            #[cfg(test)]
            write_progress,
            #[cfg(test)]
            write_pause_after,
        }
    }

    /// Identifies the physical stream selected by the host's attach handshake.
    pub fn host_attachment_id(&self) -> Option<u64> {
        self.host_attachment_id
    }

    /// Takes the receipt of the last write `send_input` queued, if one is
    /// still unclaimed.
    pub fn take_write_receipt(&mut self) -> Option<WriteReceipt> {
        self.last_write.take()
    }

    fn retired_reason(&self) -> Option<RetireReason> {
        self.retired
            .lock()
            .expect("frame retirement mutex poisoned")
            .clone()
    }

    fn ensure_active(&self) -> Result<(), FrameError> {
        self.retired_reason()
            .map_or(Ok(()), |reason| Err(reason.into_error()))
    }

    fn retire_cancelled(&mut self) {
        set_retired(&self.retired, RetireReason::Cancelled);
        let _ = self.shutdown.send(true);
    }

    #[doc(hidden)]
    pub fn cancel_reader_task(&mut self) {
        self.retire_cancelled();
    }

    #[doc(hidden)]
    pub fn cancel_writer_task(&mut self) {
        self.retire_cancelled();
    }
}

impl FrameSource for UnixSocketFrameSource {
    async fn send(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        self.ensure_active()?;
        if !matches!(
            message,
            ClientMessage::SetViewport { .. }
                | ClientMessage::SetScrollOffset { .. }
                | ClientMessage::Detach
                | ClientMessage::BindAttachment { .. }
                | ClientMessage::Input { .. }
                | ClientMessage::Paste { .. }
                | ClientMessage::ReadText { .. }
        ) {
            return Err(FrameError::Protocol(
                "message is not valid after frame attachment".into(),
            ));
        }

        let (done, result) = oneshot::channel();
        let mut guard = SendCancellationGuard::new(self);
        guard
            .source
            .outbound
            .send(WriteRequest {
                message: message.clone(),
                done,
            })
            .await
            .map_err(|_| {
                guard
                    .source
                    .retired_reason()
                    .unwrap_or(RetireReason::Eof)
                    .into_error()
            })?;
        let outcome = result.await.map_err(|_| {
            guard
                .source
                .retired_reason()
                .unwrap_or(RetireReason::Eof)
                .into_error()
        })?;
        guard.armed = false;
        outcome
    }

    fn send_input(&mut self, message: &ClientMessage) -> Result<(), FrameError> {
        self.ensure_active()?;
        if !matches!(
            message,
            ClientMessage::BindAttachment { .. }
                | ClientMessage::Input { .. }
                | ClientMessage::Paste { .. }
                | ClientMessage::SetViewport { .. }
                | ClientMessage::SetScrollOffset { .. }
        ) {
            return Err(FrameError::Protocol(
                "message is not a host input verb".into(),
            ));
        }
        // The writer task owns the socket. Nothing here waits for the write;
        // a failed write still retires the source, which the next call or
        // `recv` reports. The receipt is kept for a release to order behind.
        let (done, receipt) = oneshot::channel();
        match self.outbound.try_send(WriteRequest {
            message: message.clone(),
            done,
        }) {
            Ok(()) => {
                self.last_write = Some(receipt);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(FrameError::Backpressure),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(self
                .retired_reason()
                .unwrap_or(RetireReason::Eof)
                .into_error()),
        }
    }

    async fn recv(&mut self) -> Result<ServerMessage, FrameError> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(message);
        }
        if let Ok(message) = self.inbound.try_recv() {
            return Ok(message);
        }
        if let Some(reason) = self.retired_reason() {
            return Err(reason.into_error());
        }
        self.inbound.recv().await.ok_or_else(|| {
            self.retired_reason()
                .unwrap_or(RetireReason::Eof)
                .into_error()
        })
    }

    fn transport(&self) -> Transport {
        Transport::Direct
    }
}

impl Drop for UnixSocketFrameSource {
    fn drop(&mut self) {
        self.retire_cancelled();
    }
}

struct SendCancellationGuard<'a> {
    source: &'a mut UnixSocketFrameSource,
    armed: bool,
}

impl<'a> SendCancellationGuard<'a> {
    fn new(source: &'a mut UnixSocketFrameSource) -> Self {
        Self {
            source,
            armed: true,
        }
    }
}

impl Drop for SendCancellationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.source.retire_cancelled();
        }
    }
}

async fn run_reader(
    mut reader: SourceReadHalf,
    frames: mpsc::Sender<ServerMessage>,
    retired: Retired,
    shutdown: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> SourceReadHalf {
    loop {
        let read = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return reader,
            read = read_message_async(&mut reader, MAX_FRAME_SIZE) => read,
        };
        let message = match read {
            Ok(message) => message,
            Err(FramingError::Eof | FramingError::UnexpectedEof) => {
                set_retired(&retired, RetireReason::Eof);
                let _ = shutdown.send(true);
                return reader;
            }
            Err(FramingError::Io(error)) => {
                set_retired(&retired, RetireReason::Io(error.to_string()));
                let _ = shutdown.send(true);
                return reader;
            }
            Err(error) => {
                set_retired(&retired, RetireReason::Protocol(error.to_string()));
                let _ = shutdown.send(true);
                return reader;
            }
        };
        match frames.try_send(message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                set_retired(&retired, RetireReason::Lag);
                let _ = shutdown.send(true);
                return reader;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return reader,
        }
    }
}

async fn run_writer(
    mut writer: SourceWriteHalf,
    mut requests: mpsc::Receiver<WriteRequest>,
    retired: Retired,
    shutdown: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> SourceWriteHalf {
    loop {
        let request = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return writer,
            request = requests.recv() => match request {
                Some(request) => request,
                None => return writer,
            },
        };
        let outcome = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                let error = retired
                    .lock()
                    .expect("frame retirement mutex poisoned")
                    .clone()
                    .unwrap_or(RetireReason::Cancelled)
                    .into_error();
                let _ = request.done.send(Err(error));
                return writer;
            }
            outcome = timeout(
                CONNECT_TIMEOUT,
                write_message_async(&mut writer, &request.message),
            ) => outcome
                .map_err(|_| FrameError::Io("frame write timed out".into()))
                .and_then(|result| result.map_err(FrameError::from)),
        };
        match outcome {
            Ok(()) => {
                let _ = request.done.send(Ok(()));
            }
            Err(error) => {
                let reason = match &error {
                    FrameError::Io(detail) => RetireReason::Io(detail.clone()),
                    _ => RetireReason::Protocol(error.to_string()),
                };
                set_retired(&retired, reason);
                let _ = request.done.send(Err(error));
                let _ = shutdown.send(true);
                return writer;
            }
        }
    }
}

async fn shutdown_socket(reader: JoinHandle<SourceReadHalf>, writer: JoinHandle<SourceWriteHalf>) {
    let (reader, writer) = tokio::join!(reader, writer);
    let (Ok(reader), Ok(writer)) = (reader, writer) else {
        return;
    };
    if let Ok(mut stream) = reader.inner.reunite(writer.inner) {
        let _ = stream.shutdown().await;
    }
}

fn set_retired(retired: &Retired, reason: RetireReason) {
    let mut slot = retired.lock().expect("frame retirement mutex poisoned");
    if slot.is_none() {
        *slot = Some(reason);
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
