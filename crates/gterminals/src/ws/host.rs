//! The gterm host behind the terminal WebSocket family: attach locators, frame
//! streams and scrollback.

use std::time::Duration;

use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

use super::{
    AttachFailure, EffectUnavailable, FrameStream, HOST_UPGRADE_BUDGET, HostFrame, Locator,
};
use crate::control::{ControlError, Snapshot};
use crate::frames::{ClientMessage, FrameClient, FrameError, RenderEncoding};
use crate::host::{HostOptions, READY_DEADLINE, dial_control, open_control};
use crate::repository::Terminal;
use crate::write::BoxFuture;

/// `PROXY_FRAME_OPEN_SECONDS` in Python's `terminal_ws.py`.
const FRAME_OPEN_DEADLINE: Duration = Duration::from_secs(1);
/// `PROXY_START_SECONDS` in Python's `terminal_ws.py`.
const FRAME_START_DEADLINE: Duration = Duration::from_secs(1);
/// The size a frame connection declares before its viewer reports one.
const INITIAL_COLS: u16 = 80;
const INITIAL_ROWS: u16 = 24;

/// The default `max_bytes` of `snapshot` in Python's `host_client.py`.
const HISTORY_BYTES: usize = 262_144;
/// `SNAPSHOT_CAPTURE_ATTEMPTS` in Python's `native_runtime.py`.
const CAPTURE_ATTEMPTS: usize = 5;
/// `SNAPSHOT_CAPTURE_RETRY_SECONDS` in Python's `native_runtime.py`.
const CAPTURE_RETRY: Duration = Duration::from_millis(50);

/// Attaches viewers to the running host. It never starts or adopts one.
pub struct HostAttach {
    options: HostOptions,
}

impl HostAttach {
    pub fn new(options: HostOptions) -> Self {
        Self { options }
    }

    /// The bound Python puts on an upgrade window: the host's budget and one health
    /// interval.
    pub fn reopen_window(&self) -> Duration {
        HOST_UPGRADE_BUDGET + self.options.health_interval
    }

    /// Ask the host itself which incarnation is live.
    pub async fn locate(&self, terminal: &Terminal) -> Result<Locator, AttachFailure> {
        let Some(epoch) = terminal.host_epoch.as_deref().filter(|it| !it.is_empty()) else {
            return Err(AttachFailure::HostNotReady);
        };
        let host_terminal_id = match &terminal.locator {
            None => None,
            Some(locator) => Some(
                locator
                    .get("host_terminal_id")
                    .and_then(|id| id.as_str())
                    .ok_or(AttachFailure::LocatorFailed)?
                    .to_owned(),
            ),
        };
        let answer = timeout(READY_DEADLINE, async {
            let (mut client, info) = dial_control(&self.options).await.map_err(|_| ())?;
            let ping = client.ping().await.map_err(|_| ())?;
            Ok::<_, ()>((info.epoch, ping.generation, client.capabilities().to_vec()))
        })
        .await;
        // A host that accepts and stays silent is starting or restoring, so a later
        // try can succeed. A host that refuses cannot be attached to.
        let (live, generation, capabilities) = answer
            .map_err(|_| AttachFailure::HostNotReady)?
            .map_err(|()| AttachFailure::HostUnavailable)?;
        if live != epoch {
            return Err(AttachFailure::HostEpochStale);
        }
        Ok(Locator {
            host_epoch: live,
            generation,
            frame_socket: self.options.socket_dir.join("gterm-frames.sock"),
            host_terminal_id,
            capabilities,
        })
    }

    /// Open a frame connection and attach it to the located terminal.
    pub async fn open(
        &self,
        locator: &Locator,
        encoding: RenderEncoding,
    ) -> Result<Box<dyn FrameStream>, AttachFailure> {
        let stream = timeout(
            FRAME_OPEN_DEADLINE,
            UnixStream::connect(&locator.frame_socket),
        )
        .await
        .map_err(|_| AttachFailure::HostOpenTimeout)?
        .map_err(|_| AttachFailure::HostUnavailable)?;
        timeout(FRAME_START_DEADLINE, self.start(stream, locator, encoding))
            .await
            .map_err(|_| AttachFailure::ProxyStartTimeout)?
            .ok_or(AttachFailure::ProxyStartFailed)
    }

    async fn start(
        &self,
        stream: UnixStream,
        locator: &Locator,
        encoding: RenderEncoding,
    ) -> Option<Box<dyn FrameStream>> {
        let home = self.options.gobby_home.clone()?;
        // Read for each connection, because a login replaces it.
        let token =
            tokio::task::spawn_blocking(move || gobby_core::local_token::read_api_key_at(&home))
                .await
                .ok()?
                .ok()?;
        let mut client = FrameClient::new(stream);
        client
            .handshake(
                &locator.host_epoch,
                &token,
                encoding,
                INITIAL_COLS,
                INITIAL_ROWS,
            )
            .await
            .ok()?;
        client
            .send(&ClientMessage::AttachTerminal {
                host_terminal_id: locator.host_terminal_id.clone().unwrap_or_default(),
                reservation_id: None,
            })
            .await
            .ok()?;
        Some(Box::new(HostStream(client)))
    }

    /// The terminal's scrollback with its escape sequences. A terminal that is already
    /// gone has none.
    pub async fn history(
        &self,
        terminal: &Terminal,
        lines: usize,
    ) -> Result<Snapshot, EffectUnavailable> {
        let id = terminal
            .locator
            .as_ref()
            .and_then(|locator| locator.get("host_terminal_id")?.as_str())
            .ok_or(EffectUnavailable)?;
        let (mut client, info) = open_control(&self.options)
            .await
            .map_err(|_| EffectUnavailable)?;
        if terminal.host_epoch.as_deref() != Some(info.epoch.as_str()) {
            return Err(EffectUnavailable);
        }
        let mut attempt = 1;
        loop {
            let reply = timeout(
                READY_DEADLINE,
                client.snapshot(id, "ansi", HISTORY_BYTES, lines),
            )
            .await
            .map_err(|_| EffectUnavailable)?;
            match reply {
                Ok(snapshot) => return Ok(snapshot),
                Err(ControlError::Host { error, .. }) => match error.as_str() {
                    "not_found" | "terminal_gone" => {
                        return Ok(Snapshot {
                            mode: "ansi".into(),
                            dropped_bytes: Some(0),
                            total_bytes: Some(0),
                            ..Snapshot::default()
                        });
                    }
                    "capture_busy" | "capture_invalidated" if attempt < CAPTURE_ATTEMPTS => {}
                    _ => return Err(EffectUnavailable),
                },
                Err(_) => return Err(EffectUnavailable),
            }
            attempt += 1;
            sleep(CAPTURE_RETRY).await;
        }
    }
}

struct HostStream(FrameClient<UnixStream>);

impl FrameStream for HostStream {
    fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>> {
        Box::pin(async move {
            let (message, raw) = self.0.recv_raw().await?;
            Ok(HostFrame { message, raw })
        })
    }
}
