//! Pipe messages shared by Voice and its local speech engine.
//!
//! A codec error or cancellation during a frame leaves the stream unusable.
//! The caller owns I/O deadlines and closes the pipe on either condition.

use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Version announced in the engine's first `Ready` event.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum encoded frame body, including the tag but excluding the length prefix.
pub const MAX_FRAME_BYTES: usize = 1_048_576;

const CONTROL_TAG: u8 = 0x01;
const PCM_TAG: u8 = 0x02;
const REPLY_ID_BYTES: usize = std::mem::size_of::<u64>();

/// A command sent by Voice to the engine.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Synthesize one reply with the admitted reference recording and transcript.
    Speak {
        id: u64,
        text: String,
        reference_wav: String,
        reference_text: String,
    },
    /// Cancel synthesis of this reply.
    Cancel { id: u64 },
    /// Stop the engine.
    Shutdown,
}

/// Fixed failure classes exposed at the wire boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// The reference recording was unusable.
    InvalidReference,
    /// The engine could not synthesize speech.
    Synthesis,
    /// The reply was cancelled.
    Cancelled,
}

/// An event sent by the engine to Voice.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The engine is ready and declares its sample rate.
    Ready { protocol: u32, sample_rate: u32 },
    /// Whole signed 16-bit little-endian mono PCM samples for this reply.
    Pcm { id: u64, samples: Vec<u8> },
    /// The reply completed successfully.
    Done { id: u64 },
    /// The reply ended with a fixed failure class.
    Failed { id: u64, class: FailureClass },
}

/// A transport or protocol failure. Control data never appears in the error.
#[derive(Debug)]
pub enum WireError {
    /// The pipe failed during I/O.
    Io(io::Error),
    /// A frame body exceeded the maximum size.
    FrameTooLarge,
    /// A frame supplied no tag byte.
    EmptyFrame,
    /// The frame used an unsupported tag.
    UnknownTag,
    /// The frame was invalid for the selected direction or control type.
    InvalidControl,
    /// PCM was missing its reply ID or contained an incomplete sample.
    InvalidPcm,
    /// The engine announced another protocol version.
    UnsupportedProtocol,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Io(_) => "voice pipe I/O failed",
            Self::FrameTooLarge => "voice frame exceeds the size limit",
            Self::EmptyFrame => "voice frame has no tag",
            Self::UnknownTag => "voice frame has an unknown tag",
            Self::InvalidControl => "invalid voice control message",
            Self::InvalidPcm => "invalid voice PCM frame",
            Self::UnsupportedProtocol => "unsupported voice wire protocol",
        })
    }
}

impl std::error::Error for WireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WireError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum EngineControl {
    Ready { protocol: u32, sample_rate: u32 },
    Done { id: u64 },
    Failed { id: u64, class: FailureClass },
}

/// Read a command, returning `None` only for EOF between frames.
pub async fn read_command(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Command>, WireError> {
    let Some((tag, body)) = read_frame(reader).await? else {
        return Ok(None);
    };
    if tag != CONTROL_TAG {
        return Err(WireError::InvalidControl);
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| WireError::InvalidControl)
}

/// Write one command to the engine.
pub async fn write_command(
    writer: &mut (impl AsyncWrite + Unpin),
    command: &Command,
) -> Result<(), WireError> {
    write_control(writer, command).await
}

/// Read an engine event, returning `None` only for EOF between frames.
pub async fn read_event(reader: &mut (impl AsyncRead + Unpin)) -> Result<Option<Event>, WireError> {
    let Some((tag, mut body)) = read_frame(reader).await? else {
        return Ok(None);
    };
    if tag == PCM_TAG {
        let Some((id, samples)) = body.split_at_checked(REPLY_ID_BYTES) else {
            return Err(WireError::InvalidPcm);
        };
        check_pcm(samples)?;
        let id = u64::from_be_bytes(id.try_into().map_err(|_| WireError::InvalidPcm)?);
        drop(body.drain(..REPLY_ID_BYTES));
        return Ok(Some(Event::Pcm { id, samples: body }));
    }
    let control = serde_json::from_slice(&body).map_err(|_| WireError::InvalidControl)?;
    let event = match control {
        EngineControl::Ready {
            protocol,
            sample_rate,
        } => {
            check_protocol(protocol)?;
            Event::Ready {
                protocol,
                sample_rate,
            }
        }
        EngineControl::Done { id } => Event::Done { id },
        EngineControl::Failed { id, class } => Event::Failed { id, class },
    };
    Ok(Some(event))
}

/// Write one event to Voice.
pub async fn write_event(
    writer: &mut (impl AsyncWrite + Unpin),
    event: &Event,
) -> Result<(), WireError> {
    let control = match *event {
        Event::Ready {
            protocol,
            sample_rate,
        } => {
            check_protocol(protocol)?;
            EngineControl::Ready {
                protocol,
                sample_rate,
            }
        }
        Event::Done { id } => EngineControl::Done { id },
        Event::Failed { id, class } => EngineControl::Failed { id, class },
        Event::Pcm { id, ref samples } => {
            check_pcm(samples)?;
            return write_frame(writer, PCM_TAG, &[&id.to_be_bytes(), samples]).await;
        }
    };
    write_control(writer, &control).await
}

fn check_pcm(samples: &[u8]) -> Result<(), WireError> {
    if samples.len().is_multiple_of(2) {
        Ok(())
    } else {
        Err(WireError::InvalidPcm)
    }
}

fn check_protocol(version: u32) -> Result<(), WireError> {
    if version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(WireError::UnsupportedProtocol)
    }
}

async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<(u8, Vec<u8>)>, WireError> {
    let mut prefix = [0; 4];
    if reader.read(&mut prefix[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut prefix[1..]).await?;
    let length = u32::from_be_bytes(prefix) as usize;
    if length == 0 {
        return Err(WireError::EmptyFrame);
    }
    if length > MAX_FRAME_BYTES {
        return Err(WireError::FrameTooLarge);
    }
    let tag = reader.read_u8().await?;
    if !matches!(tag, CONTROL_TAG | PCM_TAG) {
        return Err(WireError::UnknownTag);
    }
    let mut body = vec![0; length - 1];
    reader.read_exact(&mut body).await?;
    Ok(Some((tag, body)))
}

#[derive(Default)]
struct ControlBody(Vec<u8>);

impl io::Write for ControlBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= MAX_FRAME_BYTES - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write_control(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> Result<(), WireError> {
    let mut body = ControlBody::default();
    serde_json::to_writer(&mut body, value).map_err(|error| {
        if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
            WireError::FrameTooLarge
        } else {
            WireError::InvalidControl
        }
    })?;
    write_frame(writer, CONTROL_TAG, &[&body.0]).await
}

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    tag: u8,
    parts: &[&[u8]],
) -> Result<(), WireError> {
    let length = parts
        .iter()
        .try_fold(1usize, |length, part| length.checked_add(part.len()))
        .filter(|&length| length <= MAX_FRAME_BYTES)
        .ok_or(WireError::FrameTooLarge)?;
    let length = u32::try_from(length).map_err(|_| WireError::FrameTooLarge)?;
    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_u8(tag).await?;
    for part in parts {
        writer.write_all(part).await?;
    }
    writer.flush().await?;
    Ok(())
}
