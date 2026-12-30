//! Test-only API shape for the Telegram reply speech provider.

use std::ffi::OsString;
use std::future::Future;
use std::time::Duration;

use gobby_core::child::{ChildSpec, OwnerLoss};
use gobby_voice::engine::SpeechEngine;

use super::chat_comms::TelegramReplySpeechError;

mod tests;

async fn synthesize_with<F, Output>(
    _engine: Option<&dyn SpeechEngine>,
    _text: &str,
    _output_limit: usize,
    _synthesis_timeout: Duration,
    _encode: F,
) -> Result<Option<Vec<u8>>, TelegramReplySpeechError>
where
    F: FnOnce(Vec<u8>, u32, usize) -> Output,
    Output: Future<Output = Result<Vec<u8>, TelegramReplySpeechError>>,
{
    Ok(None)
}

fn ffmpeg_args(_sample_rate: u32) -> Vec<OsString> {
    Vec::new()
}

async fn encode_with(
    _spec: ChildSpec<'_>,
    _loss: OwnerLoss,
    _pcm: Vec<u8>,
    _limit: usize,
    _timeout: Duration,
) -> Result<Vec<u8>, TelegramReplySpeechError> {
    Err(TelegramReplySpeechError)
}
