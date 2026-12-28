use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use tokenizers::Tokenizer;
use tokio_util::sync::CancellationToken;

use crate::crane::SpeechOptions;
use crate::crane::layers::mel::{MelSpectrogramConfig, compute_mel_spectrogram};
use crate::crane::qwen3_tts::config::Qwen3TTSConfig;
use crate::crane::qwen3_tts::modeling::{Qwen3TTSModel, clone_max_frames};
use crate::crane::qwen3_tts::speech_tokenizer_v2::NativeSpeechTokenizerDecoder;
use crate::files::{SAMPLE_RATE, read_model_asset, read_reference_wav};
use crate::tokenizer;

const SAMPLES_PER_FRAME: usize = 1_920;
const CODEC_BLOCK_FRAMES: usize = 300;
const CODEC_CONTEXT_FRAMES: usize = 25;
const FIRST_CHUNK_FRAMES: usize = 2;
const CHUNK_FRAMES: usize = 25;

pub(crate) struct Request {
    pub id: u64,
    pub text: String,
    pub reference_wav: PathBuf,
    pub reference_text: String,
}

pub(crate) enum Progress {
    Frame(usize),
    Pcm(Vec<i16>),
}

struct Reference {
    samples: Vec<f32>,
    tokens: Vec<u32>,
    speaker: Tensor,
    codes: Tensor,
    frames: Vec<Vec<u32>>,
    trim: usize,
}

pub(crate) struct Engine {
    model: Qwen3TTSModel,
    decoder: NativeSpeechTokenizerDecoder,
    tokenizer: Tokenizer,
    reference: Option<Reference>,
}

/// Initialization stage attached as context to a start failure. Its `Display`
/// is the only part of that failure that reaches stderr, so each stage names a
/// static file basename and never the runtime path or the underlying error.
#[derive(Clone, Copy, Debug)]
pub(crate) enum LoadStage {
    Device,
    Config,
    Tokenizer,
    Weights,
    Model,
    Codec,
}

impl std::fmt::Display for LoadStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Device => "stage=device",
            Self::Config => "stage=config file=config.json",
            Self::Tokenizer => "stage=tokenizer",
            Self::Weights => "stage=weights file=model.safetensors",
            Self::Model => "stage=model",
            Self::Codec => "stage=codec file=speech_tokenizer",
        })
    }
}

pub(crate) fn device(name: &str) -> Result<Device> {
    match name {
        "cpu" => Ok(Device::Cpu),
        #[cfg(feature = "local-tts-metal")]
        "metal" => Ok(Device::new_metal(0)?),
        _ => bail!("unsupported compute device"),
    }
}

impl Engine {
    pub(crate) fn load(dir: &Path, device: &Device) -> Result<Self> {
        use gobby_core::files_home::held_folder::HeldFolder;

        let folder = HeldFolder::hold_private(dir).context(LoadStage::Config)?;
        let config = read_model_asset(&folder, "config.json")
            .and_then(|config| Ok(serde_json::from_slice::<Qwen3TTSConfig>(&config)?))
            .context(LoadStage::Config)?;
        let tokenizer = tokenizer::load(&folder).context(LoadStage::Tokenizer)?;
        let model = {
            let weights =
                read_model_asset(&folder, "model.safetensors").context(LoadStage::Weights)?;
            let builder = VarBuilder::from_slice_safetensors(&weights, DType::F32, device)
                .context(LoadStage::Model)?;
            Qwen3TTSModel::new(&config, &builder).context(LoadStage::Model)?
        };
        let tokenizer_folder = {
            #[cfg(unix)]
            {
                folder.private_folder(std::ffi::OsStr::new("speech_tokenizer"))
            }
            #[cfg(not(unix))]
            {
                Err(gobby_core::files_home::FilesHomeError::Unsupported)
            }
        }
        .context(LoadStage::Codec)?;
        let decoder = NativeSpeechTokenizerDecoder::new(&tokenizer_folder, device)
            .context(LoadStage::Codec)?;
        if decoder.sample_rate() != SAMPLE_RATE {
            return Err(anyhow::anyhow!("unexpected codec rate").context(LoadStage::Codec));
        }
        device.synchronize().context(LoadStage::Device)?;
        Ok(Self {
            model,
            decoder,
            tokenizer,
            reference: None,
        })
    }

    pub(crate) fn synthesize(
        &mut self,
        request: &Request,
        cancel: &CancellationToken,
        mut output: impl FnMut(Progress) -> Result<()>,
    ) -> Result<()> {
        let input = tokenizer::encode(&self.tokenizer, &request.text)?;
        let reference_tokens = tokenizer::encode(&self.tokenizer, &request.reference_text)?;
        let reference_wav = read_reference_wav(&request.reference_wav)?;
        ensure!(!cancel.is_cancelled(), "speech cancelled");
        self.prepare_reference(reference_wav, reference_tokens)?;
        ensure!(!cancel.is_cancelled(), "speech cancelled");
        let result = self.generate(&input, cancel, &mut output);
        self.model.clear_kv_cache();
        result
    }

    fn prepare_reference(&mut self, samples: Vec<f32>, tokens: Vec<u32>) -> Result<()> {
        if self
            .reference
            .as_ref()
            .is_some_and(|cached| cached.samples == samples && cached.tokens == tokens)
        {
            return Ok(());
        }
        let device = &self.model.device;
        let encoder = self
            .model
            .speaker_encoder
            .as_ref()
            .context("missing speaker encoder")?;
        let mel = compute_mel_spectrogram(
            &MelSpectrogramConfig {
                n_fft: 1_024,
                hop_length: 256,
                win_length: 1_024,
                sample_rate: SAMPLE_RATE as usize,
                n_mels: 128,
                fmin: 0.0,
                fmax: 12_000.0,
            },
            &samples,
            device,
            DType::F32,
        )?;
        let speaker = encoder.forward(&mel.unsqueeze(0)?)?.squeeze(0)?;
        let reference = Tensor::new(samples.as_slice(), device)?
            .unsqueeze(0)?
            .unsqueeze(0)?;
        let codes = self.decoder.encode(&reference)?.squeeze(0)?;
        let frames = codes.to_dtype(DType::U32)?.to_vec2::<u32>()?;
        ensure!(!frames.is_empty(), "empty reference encoding");
        let reference = codes.to_dtype(DType::I64)?.transpose(0, 1)?.unsqueeze(0)?;
        let trim = self
            .decoder
            .chunked_decode(&reference, CODEC_BLOCK_FRAMES, CODEC_CONTEXT_FRAMES)?
            .dim(2)?;
        device.synchronize()?;
        self.reference = Some(Reference {
            samples,
            tokens,
            speaker,
            codes,
            frames,
            trim,
        });
        Ok(())
    }

    fn generate(
        &mut self,
        input: &[u32],
        cancel: &CancellationToken,
        output: &mut impl FnMut(Progress) -> Result<()>,
    ) -> Result<()> {
        let reference = self
            .reference
            .as_ref()
            .context("missing reference encoding")?;
        let opts = SpeechOptions {
            max_new_tokens: 512,
            temperature: 0.9,
            top_p: None,
            repetition_penalty: 1.05,
        };
        let mut state = self.model.prepare_voice_clone(
            input,
            &reference.tokens,
            &reference.codes,
            &reference.speaker,
            "auto",
            &opts,
        )?;
        let limit = clone_max_frames(input.len(), &opts);
        let mut generated = Vec::new();
        let mut emitted = 0;
        let mut done = false;
        while !done {
            let chunk_frames = if emitted == 0 {
                FIRST_CHUNK_FRAMES
            } else {
                CHUNK_FRAMES
            };
            while generated.len() - emitted < chunk_frames {
                ensure!(!cancel.is_cancelled(), "speech cancelled");
                if state.step >= limit {
                    done = true;
                    break;
                }
                let Some(frame) = self.model.generate_one_frame(&mut state, &generated)? else {
                    done = true;
                    break;
                };
                generated.push(frame);
                output(Progress::Frame(state.step))?;
            }
            ensure!(!cancel.is_cancelled(), "speech cancelled");
            if emitted < generated.len() {
                let samples = decode(&self.model, &self.decoder, reference, &generated, emitted)?;
                ensure!(!cancel.is_cancelled(), "speech cancelled");
                output(Progress::Pcm(samples))?;
                emitted = generated.len();
            }
        }
        ensure!(emitted > 0, "empty speech");
        Ok(())
    }
}

/// Preserve the decoder's block boundaries and exclude reference and previously emitted audio.
fn decode(
    model: &Qwen3TTSModel,
    decoder: &NativeSpeechTokenizerDecoder,
    reference: &Reference,
    generated: &[Vec<u32>],
    emitted: usize,
) -> Result<Vec<i16>> {
    let mut codes = reference.frames.clone();
    codes.extend_from_slice(generated);
    let from = reference.trim + emitted * SAMPLES_PER_FRAME;
    ensure!(
        from < codes.len() * SAMPLES_PER_FRAME,
        "invalid reference trim"
    );
    let first_block = from / (CODEC_BLOCK_FRAMES * SAMPLES_PER_FRAME) * CODEC_BLOCK_FRAMES;
    let max_id = model.config.talker_config.code_predictor_config.vocab_size as u32 - 1;
    let mut output = Vec::new();
    for start in (first_block..codes.len()).step_by(CODEC_BLOCK_FRAMES) {
        let end = (start + CODEC_BLOCK_FRAMES).min(codes.len());
        let context = start.min(CODEC_CONTEXT_FRAMES);
        let flat: Vec<i64> = codes[start - context..end]
            .iter()
            .flat_map(|frame| frame.iter().map(|&code| i64::from(code.min(max_id))))
            .collect();
        let tensor = Tensor::new(flat.as_slice(), &model.device)?
            .reshape((end - start + context, codes[0].len()))?
            .transpose(0, 1)?
            .unsqueeze(0)?;
        let audio = decoder.decode_chunk(&tensor, context)?.flatten_all()?;
        ensure!(
            audio.elem_count() == (end - start) * SAMPLES_PER_FRAME,
            "unexpected codec length"
        );
        let skip = from.saturating_sub(start * SAMPLES_PER_FRAME);
        for sample in audio
            .narrow(0, skip, audio.elem_count() - skip)?
            .to_vec1::<f32>()?
        {
            ensure!(
                sample.is_finite() && sample.abs() < 1.0,
                "invalid or clipped codec sample"
            );
            // Reserve one PCM code at each rail without clipping the codec signal.
            output.push((sample * 32_766.0).round() as i16);
        }
    }
    Ok(output)
}
