use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use tokio::time::Instant;
use whisper_rs::{
    WhisperContext, WhisperContextParameters, WhisperVadContext, WhisperVadContextParams,
};

use super::LazyWhisper;

// Both pinned formats use the little-endian whisper.cpp GGML header.
const GGML_MAGIC: [u8; 4] = 0x67676d6c_u32.to_le_bytes();

/// The dormant native Whisper model and voice activity detector.
#[derive(Debug)]
pub struct NativeWhisper {
    /// The loaded speech model.
    pub model: WhisperContext,
    /// The loaded voice activity detector.
    pub vad: WhisperVadContext,
}

impl LazyWhisper<NativeWhisper> {
    /// Initialize native Whisper from the confined, verified local cache.
    ///
    /// The native constructors cannot be aborted. The deadline bounds the caller's wait,
    /// and the lazy slot stays occupied until the blocking load exits.
    pub async fn initialize_native(
        &self,
        deadline: Instant,
        use_gpu: bool,
    ) -> io::Result<Arc<NativeWhisper>> {
        self.initialize(deadline, move |model_file, vad_file, control| {
            control.check()?;
            let model = load_model(&descriptor_path(&model_file), use_gpu)?;
            control.check()?;
            let vad = load_vad(&descriptor_path(&vad_file), use_gpu)?;
            control.check()?;
            Ok(NativeWhisper { model, vad })
        })
        .await
    }
}

pub(super) fn descriptor_path(file: &File) -> String {
    #[cfg(target_os = "linux")]
    let directory = "/proc/self/fd";
    #[cfg(target_os = "macos")]
    let directory = "/dev/fd";

    format!("{directory}/{}", file.as_raw_fd())
}

pub(super) fn load_model(path: &str, use_gpu: bool) -> io::Result<WhisperContext> {
    check_header(path)?;
    let mut params = WhisperContextParameters::default();
    params.use_gpu(use_gpu);
    WhisperContext::new_with_params(path, params)
        .map_err(|_| io::Error::other("native Whisper model initialization failed"))
}

pub(super) fn load_vad(path: &str, use_gpu: bool) -> io::Result<WhisperVadContext> {
    check_header(path)?;
    let mut params = WhisperVadContextParams::default();
    params.set_use_gpu(use_gpu);
    WhisperVadContext::new(path, params)
        .map_err(|_| io::Error::other("native Whisper VAD initialization failed"))
}

fn check_header(path: &str) -> io::Result<()> {
    let mut header = [0; GGML_MAGIC.len()];
    // Opening /dev/fd can share the held file's offset. Leave it at the position
    // set by verification so the native constructor starts at the header.
    match File::open(path)?.read_exact_at(&mut header, 0) {
        Ok(()) if header == GGML_MAGIC => Ok(()),
        Ok(()) => Err(io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(io::ErrorKind::InvalidData.into())
        }
        Err(error) => Err(error),
    }
}
