//! Native Telegram reply synthesis and bounded Ogg Opus encoding.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use gobby_core::child::{
    ChildSpec, LookupMode, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog,
    resolve_executable,
};
use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::BoxFut;
use gobby_voice::engine::{SpeechEngine, SpeechRuntime};
use gobby_voice::text::normalize_tts_text;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::{self, Instant};

use super::chat_comms::{TelegramReplySpeech, TelegramReplySpeechError};
use super::outbound::outbound_attachment_limit;

#[cfg(test)]
mod tests;

const PCM_BYTE_LIMIT: usize = 25 * 1024 * 1024;
const SYNTHESIS_DEADLINE: Duration = Duration::from_secs(30);
const ENCODER_DEADLINE: Duration = Duration::from_secs(30);
const ENCODER_REAP_BUDGET: Duration = Duration::from_secs(1);

struct Encoder {
    executable: OsString,
    cwd: PathBuf,
    watchdog_executable: PathBuf,
}

pub(crate) struct NativeTelegramReplySpeech {
    config: watch::Receiver<ConfigEpoch>,
    speech: Arc<SpeechRuntime>,
    encoder: Option<Encoder>,
}

impl NativeTelegramReplySpeech {
    /// Resolve the fixed encoder from the daemon's startup environment at host construction.
    pub(crate) fn new(
        config: watch::Receiver<ConfigEpoch>,
        speech: Arc<SpeechRuntime>,
        cwd: &Path,
    ) -> Self {
        let search_path = std::env::var_os("PATH");
        let executable = resolve_executable(
            OsStr::new("ffmpeg"),
            cwd,
            search_path.as_deref(),
            LookupMode::AbsolutePathOnly,
        );
        let encoder = executable.and_then(|executable| {
            let watchdog_executable = std::env::current_exe().ok()?;
            Some(Encoder {
                executable,
                cwd: cwd.to_owned(),
                watchdog_executable,
            })
        });
        Self {
            config,
            speech,
            encoder,
        }
    }
}

impl TelegramReplySpeech for NativeTelegramReplySpeech {
    fn synthesize_ogg<'a>(
        &'a self,
        text: &'a str,
    ) -> BoxFut<'a, Result<Option<Vec<u8>>, TelegramReplySpeechError>> {
        Box::pin(async move {
            let (engine, output_limit) = {
                let epoch = self.config.borrow();
                let Some(engine) = self.speech.engine(&epoch) else {
                    return Ok(None);
                };
                let output_limit = outbound_attachment_limit(&epoch, "telegram")
                    .and_then(|limit| usize::try_from(limit).ok())
                    .ok_or(TelegramReplySpeechError)?;
                (engine, output_limit)
            };
            synthesize_with(
                Some(engine.as_ref()),
                text,
                output_limit,
                SYNTHESIS_DEADLINE,
                |pcm, rate, limit| async move {
                    let encoder = self.encoder.as_ref().ok_or(TelegramReplySpeechError)?;
                    let spec = ChildSpec::new(encoder.executable.clone(), encoder.cwd.clone())
                        .args(ffmpeg_args(rate));
                    let loss = OwnerLoss::ReapTree {
                        watchdog: Watchdog::new(&encoder.watchdog_executable),
                    };
                    encode_with(spec, loss, pcm, limit, ENCODER_DEADLINE).await
                },
            )
            .await
        })
    }
}

async fn synthesize_with<F, Output>(
    engine: Option<&dyn SpeechEngine>,
    text: &str,
    output_limit: usize,
    synthesis_timeout: Duration,
    encode: F,
) -> Result<Option<Vec<u8>>, TelegramReplySpeechError>
where
    F: FnOnce(Vec<u8>, u32, usize) -> Output,
    Output: Future<Output = Result<Vec<u8>, TelegramReplySpeechError>>,
{
    let Some(engine) = engine else {
        return Ok(None);
    };
    let text = normalize_tts_text(text);
    if text.is_empty() {
        return Err(TelegramReplySpeechError);
    }

    let (pcm, rate) = time::timeout(synthesis_timeout, async {
        let mut stream = engine
            .synthesize(&text)
            .await
            .map_err(|_| TelegramReplySpeechError)?;
        let mut pcm = Vec::new();
        let mut rate = None;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| TelegramReplySpeechError)?;
            if chunk.pcm.is_empty() {
                continue;
            }
            if chunk.sample_rate == 0 || *rate.get_or_insert(chunk.sample_rate) != chunk.sample_rate
            {
                return Err(TelegramReplySpeechError);
            }
            if chunk.pcm.len() > PCM_BYTE_LIMIT - pcm.len() {
                return Err(TelegramReplySpeechError);
            }
            pcm.extend_from_slice(&chunk.pcm);
        }
        Ok((pcm, rate.ok_or(TelegramReplySpeechError)?))
    })
    .await
    .map_err(|_| TelegramReplySpeechError)??;

    checked_ogg(encode(pcm, rate, output_limit).await?, output_limit).map(Some)
}

fn ffmpeg_args(sample_rate: u32) -> Vec<OsString> {
    let rate = sample_rate.to_string();
    [
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "s16le",
        "-ar",
        &rate,
        "-ac",
        "1",
        "-i",
        "pipe:0",
        "-c:a",
        "libopus",
        "-b:a",
        "32k",
        "-vbr",
        "on",
        "-application",
        "voip",
        "-f",
        "ogg",
        "pipe:1",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

async fn encode_with(
    spec: ChildSpec<'_>,
    loss: OwnerLoss,
    pcm: Vec<u8>,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, TelegramReplySpeechError> {
    let deadline = Instant::now() + timeout;
    let stop = StopLadder::immediate_force(ENCODER_REAP_BUDGET);
    let spec = spec
        .stdin(StdioSpec::Piped)
        .stdout(StdioSpec::Piped)
        .stderr(StdioSpec::Null)
        .stop(stop);
    let mut child = time::timeout_at(deadline, OwnedChild::spawn(spec, loss))
        .await
        .map_err(|_| TelegramReplySpeechError)?
        .map_err(|_| TelegramReplySpeechError)?;
    let mut stdin = child.take_stdin().ok_or(TelegramReplySpeechError)?;
    let mut stdout = child.take_stdout().ok_or(TelegramReplySpeechError)?;
    let write = async move {
        stdin
            .write_all(&pcm)
            .await
            .map_err(|_| TelegramReplySpeechError)?;
        stdin.shutdown().await.map_err(|_| TelegramReplySpeechError)
    };
    let read = async move {
        let mut output = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            let count = stdout
                .read(&mut buffer)
                .await
                .map_err(|_| TelegramReplySpeechError)?;
            if count == 0 {
                return checked_ogg(output, limit);
            }
            if count > limit - output.len() {
                return Err(TelegramReplySpeechError);
            }
            output.extend_from_slice(&buffer[..count]);
        }
    };
    let wait = async {
        let status = child.wait().await.map_err(|_| TelegramReplySpeechError)?;
        status
            .success()
            .then_some(())
            .ok_or(TelegramReplySpeechError)
    };
    let result = time::timeout_at(deadline, async { tokio::try_join!(write, read, wait) }).await;
    match result {
        Ok(Ok(((), output, ()))) => Ok(output),
        _ => {
            // Dropping the owned handle also stops and reaps a cancelled encoder.
            let _ = child.stop(stop).await;
            Err(TelegramReplySpeechError)
        }
    }
}

fn checked_ogg(output: Vec<u8>, limit: usize) -> Result<Vec<u8>, TelegramReplySpeechError> {
    if output.len() <= limit && output.starts_with(b"OggS") {
        Ok(output)
    } else {
        Err(TelegramReplySpeechError)
    }
}
