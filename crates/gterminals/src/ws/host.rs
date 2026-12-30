//! The gterm host behind the terminal WebSocket family: attach locators, frame
//! streams and scrollback.

#[cfg(unix)]
use std::sync::Arc;
use std::{collections::HashMap, time::Duration};

#[cfg(unix)]
use tokio::io::AsyncWriteExt;
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
use tokio::sync::Mutex;
#[cfg(unix)]
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::{AttachFailure, EffectUnavailable, FrameStream, HOST_UPGRADE_BUDGET, Locator};
#[cfg(unix)]
use super::{FrameControl, HostFrame};
#[cfg(unix)]
use crate::control::ControlError;
use crate::control::Snapshot;
use crate::frames::RenderEncoding;
#[cfg(unix)]
use crate::frames::{
    ClientMessage, FrameClient, FrameError, ServerMessage, encode_frame, recv_raw,
};
use crate::host::HostOptions;
#[cfg(unix)]
use crate::host::{READY_DEADLINE, dial_control, open_control};
#[cfg(unix)]
use crate::repository::State;
use crate::repository::Terminal;
#[cfg(unix)]
use crate::write::BoxFuture;

/// `PROXY_FRAME_OPEN_SECONDS` in Python's `terminal_ws.py`.
#[cfg(unix)]
const FRAME_OPEN_DEADLINE: Duration = Duration::from_secs(1);
/// Budget for starting the native frame stream, including host acknowledgement.
#[cfg(unix)]
const FRAME_START_DEADLINE: Duration = Duration::from_secs(1);
/// The size a frame connection declares before its viewer reports one.
#[cfg(unix)]
const INITIAL_COLS: u16 = 80;
#[cfg(unix)]
const INITIAL_ROWS: u16 = 24;

/// The default `max_bytes` of `snapshot` in Python's `host_client.py`.
#[cfg(unix)]
const HISTORY_BYTES: usize = 262_144;
/// `SNAPSHOT_CAPTURE_ATTEMPTS` in Python's `native_runtime.py`.
#[cfg(unix)]
const CAPTURE_ATTEMPTS: usize = 5;
/// `SNAPSHOT_CAPTURE_RETRY_SECONDS` in Python's `native_runtime.py`.
#[cfg(unix)]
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
    #[cfg(unix)]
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
    #[cfg(unix)]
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
        .map_err(|err| match rustix::io::Errno::from_io_error(&err) {
            Some(rustix::io::Errno::MFILE | rustix::io::Errno::NFILE) => {
                AttachFailure::DescriptorExhausted
            }
            _ => AttachFailure::HostUnavailable,
        })?;
        timeout(FRAME_START_DEADLINE, self.start(stream, locator, encoding))
            .await
            .map_err(|_| AttachFailure::ProxyStartTimeout)?
    }

    #[cfg(unix)]
    async fn start(
        &self,
        stream: UnixStream,
        locator: &Locator,
        encoding: RenderEncoding,
    ) -> Result<Box<dyn FrameStream>, AttachFailure> {
        let failed = AttachFailure::ProxyStartFailed;
        let home = self.options.gobby_home.clone().ok_or(failed)?;
        // Read for each connection, because a login replaces it.
        let token =
            tokio::task::spawn_blocking(move || gobby_core::local_token::read_api_key_at(&home))
                .await
                .map_err(|_| failed)?
                .map_err(|_| failed)?;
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
            .map_err(|_| failed)?;
        let host_terminal_id = locator.host_terminal_id.as_deref().unwrap_or_default();
        let attach = if locator
            .capabilities
            .iter()
            .any(|capability| capability == "proxy_attachment_counts")
        {
            ClientMessage::AttachProxyTerminal {
                host_terminal_id: host_terminal_id.to_owned(),
            }
        } else {
            ClientMessage::AttachTerminal {
                host_terminal_id: host_terminal_id.to_owned(),
                reservation_id: None,
            }
        };
        client.send(&attach).await.map_err(|_| failed)?;
        match client.recv().await.map_err(|_| failed)? {
            ServerMessage::Attached {
                host_terminal_id: acknowledged,
                ..
            } if acknowledged == host_terminal_id => {}
            ServerMessage::Error { code, .. } if code == "capacity" => {
                return Err(AttachFailure::HostCapacity);
            }
            ServerMessage::Error { code, .. } if code == "descriptor_exhausted" => {
                return Err(AttachFailure::DescriptorExhausted);
            }
            _ => return Err(failed),
        }
        let (reader, writer) = client.into_inner().into_split();
        Ok(Box::new(HostStream {
            reader,
            writer: Arc::new(HostWriter(Mutex::new(Some(writer)))),
        }))
    }

    /// Resolve inventory against one live host snapshot. Stored coordinates
    /// and process IDs can outlive a host generation or terminal attempt.
    #[cfg(unix)]
    pub async fn inventory_locators(
        &self,
        rows: &[Terminal],
    ) -> HashMap<Uuid, (Locator, Option<i64>)> {
        if !rows.iter().any(|row| {
            matches!(row.state, State::Pending | State::Live) && row.host_epoch.is_some()
        }) {
            return HashMap::new();
        }
        let answer = timeout(READY_DEADLINE, async {
            let (mut client, info) = dial_control(&self.options).await.ok()?;
            let inventory = client.list().await.ok()?;
            Some((info, inventory))
        })
        .await;
        let Ok(Some((info, inventory))) = answer else {
            return HashMap::new();
        };
        let by_id: HashMap<_, _> = inventory
            .terminals
            .iter()
            .filter_map(|entry| Some((entry["host_terminal_id"].as_str()?, entry)))
            .collect();
        rows.iter()
            .filter_map(|row| {
                if !matches!(row.state, State::Pending | State::Live)
                    || row.host_epoch.as_deref() != Some(info.epoch.as_str())
                {
                    return None;
                }
                let id = row.locator.as_ref()?["host_terminal_id"].as_str()?;
                let entry = by_id.get(id)?;
                if entry["terminal_id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    != Some(row.id)
                    || entry["observation_state"] != "live"
                    || entry["commit_state"] != "committed"
                {
                    return None;
                }
                let saved_pid = row
                    .process
                    .as_ref()
                    .and_then(|process| process["pgid"].as_i64());
                let pid = entry["pgid"]
                    .as_i64()
                    .filter(|pid| *pid > 0 && row.state == State::Live && Some(*pid) == saved_pid);
                Some((
                    row.id,
                    (
                        Locator {
                            host_epoch: info.epoch.clone(),
                            generation: None,
                            frame_socket: self.options.socket_dir.join("gterm-frames.sock"),
                            host_terminal_id: Some(id.to_owned()),
                            capabilities: Vec::new(),
                        },
                        pid,
                    ),
                ))
            })
            .collect()
    }

    /// Resize the terminal on the host incarnation its row names.
    #[cfg(unix)]
    pub async fn resize(
        &self,
        terminal: &Terminal,
        rows: u16,
        cols: u16,
    ) -> Result<(), EffectUnavailable> {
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
        timeout(READY_DEADLINE, client.resize(id, rows, cols))
            .await
            .map_err(|_| EffectUnavailable)?
            .map_err(|_| EffectUnavailable)
    }

    /// The terminal's scrollback with its escape sequences. A terminal that is already
    /// gone has none.
    #[cfg(unix)]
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

#[cfg(not(unix))]
impl HostAttach {
    pub async fn locate(&self, _terminal: &Terminal) -> Result<Locator, AttachFailure> {
        Err(AttachFailure::HostUnavailable)
    }

    pub async fn open(
        &self,
        _locator: &Locator,
        _encoding: RenderEncoding,
    ) -> Result<Box<dyn FrameStream>, AttachFailure> {
        Err(AttachFailure::HostUnavailable)
    }

    pub async fn inventory_locators(
        &self,
        _rows: &[Terminal],
    ) -> HashMap<Uuid, (Locator, Option<i64>)> {
        HashMap::new()
    }

    pub async fn history(
        &self,
        _terminal: &Terminal,
        _lines: usize,
    ) -> Result<Snapshot, EffectUnavailable> {
        Err(EffectUnavailable)
    }

    pub async fn resize(
        &self,
        _terminal: &Terminal,
        _rows: u16,
        _cols: u16,
    ) -> Result<(), EffectUnavailable> {
        Err(EffectUnavailable)
    }
}

#[cfg(unix)]
struct HostStream {
    reader: OwnedReadHalf,
    writer: Arc<HostWriter>,
}

#[cfg(unix)]
impl FrameStream for HostStream {
    fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>> {
        Box::pin(async move {
            let (message, raw) = recv_raw(&mut self.reader).await?;
            Ok(HostFrame { message, raw })
        })
    }

    fn control(&self) -> Option<Arc<dyn FrameControl>> {
        Some(self.writer.clone())
    }
}

#[cfg(unix)]
struct HostWriter(Mutex<Option<OwnedWriteHalf>>);

#[cfg(unix)]
impl FrameControl for HostWriter {
    fn send<'a>(&'a self, message: &'a ClientMessage) -> BoxFuture<'a, Result<(), FrameError>> {
        Box::pin(async move {
            let bytes = encode_frame(message)?;
            let mut slot = self.0.lock().await;
            // Cancellation after partial I/O drops the write half and leaves the
            // slot empty, so another command cannot follow a truncated frame.
            let mut writer = slot.take().ok_or(FrameError::Closed)?;
            timeout(FRAME_START_DEADLINE, writer.write_all(&bytes))
                .await
                .map_err(|_| FrameError::Closed)??;
            *slot = Some(writer);
            Ok(())
        })
    }
}
