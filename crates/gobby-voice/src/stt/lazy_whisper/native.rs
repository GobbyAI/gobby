use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use tokio::time::Instant;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadContext,
    WhisperVadContextParams, WhisperVadParams, get_lang_max_id, get_lang_str, get_lang_str_full,
};

use super::{LazyWhisper, WhisperLoadControl};
use crate::stt::artifact::ArtifactRequest;
use crate::stt::artifact_client::ArtifactClients;
use crate::stt::artifact_resolver::fetch_chunks;
use crate::stt::{
    SttError, TranscriptSegment, Transcription, TranscriptionTask, WhisperInferenceOptions,
};

// Both pinned formats use the little-endian whisper.cpp GGML header.
const GGML_MAGIC: [u8; 4] = 0x67676d6c_u32.to_le_bytes();
const MIN_VAD_SILENCE_MS: i32 = 500;
const PROMPT_TOKEN_LIMIT: usize = 223;

/// The dormant native Whisper model and voice activity detector.
#[derive(Debug)]
pub struct NativeWhisper {
    /// The loaded speech model.
    pub model: WhisperContext,
    /// The loaded voice activity detector.
    pub vad: WhisperVadContext,
    vad_file: File,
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
        self.initialize(deadline, native_loader(use_gpu)).await
    }

    pub(in crate::stt) async fn initialize_fetching_native(
        &self,
        deadline: Instant,
        use_gpu: bool,
        model: String,
    ) -> io::Result<Arc<NativeWhisper>> {
        self.initialize_with_fetch(
            deadline,
            async move { fetch_chunks(&ArtifactClients::new()?, ArtifactRequest::Model(&model)).await },
            async { fetch_chunks(&ArtifactClients::new()?, ArtifactRequest::Vad).await },
            native_loader(use_gpu),
        )
        .await
    }
}

fn native_loader(
    use_gpu: bool,
) -> impl FnOnce(File, File, WhisperLoadControl) -> io::Result<NativeWhisper> {
    move |model_file, vad_file, control| {
        control.check()?;
        let model = load_model(&descriptor_path(&model_file), use_gpu)?;
        control.check()?;
        let vad = load_vad(&descriptor_path(&vad_file), use_gpu)?;
        control.check()?;
        Ok(NativeWhisper {
            model,
            vad,
            vad_file,
        })
    }
}

impl NativeWhisper {
    pub(in crate::stt) fn transcribe(
        &self,
        samples: &[f32],
        options: WhisperInferenceOptions,
    ) -> Result<Transcription, SttError> {
        let language = inference_language(options.language.as_deref())?;
        let prompt = options.prompt.as_deref().unwrap_or_default().trim();
        let prompt_tokens = if prompt.is_empty() {
            Vec::new()
        } else {
            if prompt.contains('\0') || prompt.len() >= i32::MAX as usize {
                return Err(SttError::InvalidAudio);
            }
            let prompt = format!(" {prompt}");
            self.model
                .tokenize(&prompt, prompt.len())
                .map_err(|_| SttError::InvalidAudio)?
        };
        let prompt_tokens =
            &prompt_tokens[prompt_tokens.len().saturating_sub(PROMPT_TOKEN_LIMIT)..];

        // The inference slot serializes access to this descriptor. On macOS the
        // native /dev/fd open can share its file offset with the held descriptor.
        let mut vad_file = &self.vad_file;
        vad_file
            .seek(SeekFrom::Start(0))
            .map_err(|_| SttError::Failed)?;
        let vad_path = descriptor_path(vad_file);
        let params = inference_params(options.task, language, &vad_path, prompt_tokens);

        options.control.check().map_err(|_| SttError::Timeout)?;
        let mut state = self.model.create_state().map_err(|_| SttError::Failed)?;
        options.control.check().map_err(|_| SttError::Timeout)?;
        let result = state.full(params, samples);
        options.control.check().map_err(|_| SttError::Timeout)?;
        result.map_err(|_| SttError::Failed)?;

        let mut text = String::new();
        let mut segments = Vec::new();
        for segment in state.as_iter() {
            let segment_text = segment.to_str_lossy().map_err(|_| SttError::Failed)?;
            text.push_str(&segment_text);
            segments.push(TranscriptSegment {
                text: segment_text.trim().to_owned(),
                start: Some(segment.start_timestamp() as f64 / 100.0),
                end: Some(segment.end_timestamp() as f64 / 100.0),
            });
        }
        Ok(Transcription {
            text: text.trim().to_owned(),
            segments,
            language: get_lang_str(state.full_lang_id_from_state()).map(str::to_owned),
            task: options.task,
        })
    }
}

pub(super) fn inference_language(language: Option<&str>) -> Result<Option<&'static str>, SttError> {
    match language {
        None | Some("" | "auto") => Ok(None),
        Some(language) => (0..=get_lang_max_id())
            .find(|&id| {
                get_lang_str(id) == Some(language) || get_lang_str_full(id) == Some(language)
            })
            .and_then(get_lang_str)
            .map(Some)
            .ok_or(SttError::InvalidAudio),
    }
}

pub(super) fn inference_params<'tokens>(
    task: TranscriptionTask,
    language: Option<&'static str>,
    vad_path: &str,
    prompt_tokens: &'tokens [i32],
) -> FullParams<'static, 'tokens> {
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_translate(task == TranscriptionTask::Translate);
    params.set_language(language);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_tokens(prompt_tokens);
    params.set_vad_model_path(Some(vad_path));
    let mut vad = WhisperVadParams::default();
    vad.set_min_silence_duration(MIN_VAD_SILENCE_MS);
    params.set_vad_params(vad);
    params.enable_vad(true);
    params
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
