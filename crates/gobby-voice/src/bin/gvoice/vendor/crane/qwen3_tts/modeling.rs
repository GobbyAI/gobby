//! Codec generation and request-local autoregressive state.
use super::super::SpeechOptions;
use super::config::Qwen3TTSConfig;
use super::speaker::SpeakerEncoder;
use super::talker::TalkerModel;
use candle_core::{DType, Device, Module, Result, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::generation::LogitsProcessor;

// ═══════════════════════════════════════════════════════════════════════
//  Streaming state
// ═══════════════════════════════════════════════════════════════════════

/// Per-generation mutable state for incremental speech synthesis.
///
/// Holds all state needed to continue the autoregressive loop across multiple
/// calls to [`Qwen3TTSModel::generate_one_frame`]. Created by
/// [`Qwen3TTSModel::prepare_voice_clone`] and owned by the generating request.
pub struct StreamingState {
    /// Last hidden state from the talker transformer, shape `[1, 1, D]`.
    pub past_hidden: Tensor,
    /// Number of tokens in the prefill (positions 0..prefill_len in the KV cache).
    pub prefill_len: usize,
    /// Number of codec frames generated so far.
    pub step: usize,
    pub(super) logits_processor: LogitsProcessor,
    pub(super) suppress_mask: Tensor,
    pub(super) eos_suppress_mask: Tensor,
    pub(super) eos_token_id: u32,
    pub(super) trailing_text_hidden: Tensor,
    pub(super) trailing_len: usize,
    pub(super) tts_pad_embed: Tensor,
    pub(super) repetition_penalty: f32,
    pub(super) temperature: f64,
    pub(super) top_p: Option<f64>,
}

// ═══════════════════════════════════════════════════════════════════════
//  Full Qwen3-TTS Model
// ═══════════════════════════════════════════════════════════════════════

/// Top-level Qwen3-TTS model — owns the talker and generates speech codec tokens.
/// Code-to-waveform conversion is handled by the speech tokenizer decoder backend.
pub struct Qwen3TTSModel {
    pub talker: TalkerModel,
    pub speaker_encoder: Option<SpeakerEncoder>,
    pub config: Qwen3TTSConfig,
    pub device: Device,
    pub dtype: DType,
}

impl Qwen3TTSModel {
    /// # Errors
    ///
    /// Returns an error if required talker weight tensors are missing or have
    /// mismatched shapes in `vb`.
    pub fn new(config: &Qwen3TTSConfig, vb: &VarBuilder) -> Result<Self> {
        let device = vb.device().clone();
        let dtype = vb.dtype();
        let talker = TalkerModel::new(&config.talker_config, &vb.pp("talker"))?;
        let speaker_encoder = if config.tts_model_type.as_deref() == Some("base") {
            // Speaker encoder must run in F32 for accurate x-vector extraction.
            // BF16 loses too much precision in the ECAPA-TDNN and produces
            // wrong speaker embeddings (voice not cloned). Matches vendor.
            let se_vb = vb.pp("speaker_encoder").set_dtype(DType::F32);
            Some(SpeakerEncoder::new(&config.speaker_encoder_config, &se_vb)?)
        } else {
            None
        };
        Ok(Self {
            talker,
            speaker_encoder,
            config: config.clone(),
            device,
            dtype,
        })
    }

    pub fn clear_kv_cache(&mut self) {
        self.talker.clear_kv_cache();
    }

    /// Build a lower-triangular causal attention mask.
    /// Shape: `[1, 1, seq_len, seq_len]`, with 0.0 for allowed and -inf for blocked.
    fn build_causal_mask(seq_len: usize, device: &Device, dtype: DType) -> Result<Tensor> {
        let mut mask_data = vec![0f32; seq_len * seq_len];
        for i in 0..seq_len {
            for j in (i + 1)..seq_len {
                mask_data[i * seq_len + j] = f32::NEG_INFINITY;
            }
        }
        let mask = Tensor::new(mask_data.as_slice(), device)?
            .reshape((1, 1, seq_len, seq_len))?
            .to_dtype(dtype)?;
        Ok(mask)
    }

    fn initialize_stream(
        &mut self,
        prefill_embeds: Tensor,
        trailing_text_hidden: Tensor,
        tts_pad_embed: Tensor,
        opts: &SpeechOptions,
    ) -> Result<StreamingState> {
        let prefill_len = prefill_embeds.dim(1)?;
        let causal_mask = Self::build_causal_mask(prefill_len, &self.device, self.dtype)?;
        let hidden_states = self
            .talker
            .forward_embeds(&prefill_embeds, Some(&causal_mask), 0)?;

        let eos_token_id = self.config.talker_config.codec_eos_token_id as u32;
        let logits_processor = LogitsProcessor::from_sampling(
            42,
            candle_transformers::generation::Sampling::TopKThenTopP {
                k: 50,
                p: opts.top_p.unwrap_or(1.0),
                temperature: opts.temperature,
            },
        );

        let vocab_size = self.config.talker_config.vocab_size;
        let suppress_start = vocab_size.saturating_sub(1024);
        let mut suppress_mask_data = vec![0f32; vocab_size];
        for (i, mask) in suppress_mask_data
            .iter_mut()
            .enumerate()
            .skip(suppress_start)
        {
            if i as u32 != eos_token_id {
                *mask = f32::NEG_INFINITY;
            }
        }
        let suppress_mask = Tensor::new(suppress_mask_data.as_slice(), &self.device)?;
        let mut eos_suppress_data = vec![0f32; vocab_size];
        eos_suppress_data[eos_token_id as usize] = f32::NEG_INFINITY;
        let eos_suppress_mask = Tensor::new(eos_suppress_data.as_slice(), &self.device)?;

        let seq_len = hidden_states.dim(1)?;
        let past_hidden = hidden_states.narrow(1, seq_len - 1, 1)?;
        let trailing_len = trailing_text_hidden.dim(1)?;

        Ok(StreamingState {
            past_hidden,
            prefill_len,
            step: 0,
            logits_processor,
            suppress_mask,
            eos_suppress_mask,
            eos_token_id,
            trailing_text_hidden,
            trailing_len,
            tts_pad_embed,
            repetition_penalty: opts.repetition_penalty,
            temperature: opts.temperature,
            top_p: opts.top_p,
        })
    }

    /// Generate one codec frame in the autoregressive loop.
    ///
    /// Returns `Some(frame_codes)` if a frame was produced, or `None` when
    /// generation is complete (EOS token seen). The caller is responsible for
    /// checking the step count against `max_new_tokens` before calling this.
    ///
    /// `all_codes` is the accumulation of previously generated frames, used
    /// for repetition penalty computation.
    pub fn generate_one_frame(
        &mut self,
        state: &mut StreamingState,
        all_codes: &[Vec<u32>],
    ) -> Result<Option<Vec<u32>>> {
        let step = state.step;

        let logits = self
            .talker
            .predict_first_code(&state.past_hidden)?
            .squeeze(0)?
            .squeeze(0)?
            .to_dtype(DType::F32)?;

        let logits = if state.repetition_penalty != 1.0 && !all_codes.is_empty() {
            let recent: Vec<u32> = all_codes.iter().map(|c: &Vec<u32>| c[0]).collect();
            candle_transformers::utils::apply_repeat_penalty(
                &logits,
                state.repetition_penalty,
                &recent,
            )?
        } else {
            logits
        };

        let logits = if step < 2 {
            (logits + &state.suppress_mask + &state.eos_suppress_mask)?
        } else {
            (logits + &state.suppress_mask)?
        };

        let first_code = state.logits_processor.sample(&logits)?;
        if first_code == state.eos_token_id {
            return Ok(None);
        }

        let talker_hidden_1d = state.past_hidden.squeeze(0)?.squeeze(0)?;
        let remaining_codes = self.talker.code_predictor.predict(
            &talker_hidden_1d,
            first_code,
            &self.talker.codec_embedding,
            &self.device,
            state.temperature,
            state.top_p,
        )?;

        let mut frame_codes = vec![first_code];
        frame_codes.extend(remaining_codes);

        let mut sum_embed = self
            .talker
            .codec_embedding
            .forward(&Tensor::new(&[first_code], &self.device)?)?;
        for (i, &code) in frame_codes[1..].iter().enumerate() {
            let embed = self.talker.code_predictor.codec_embeddings[i]
                .forward(&Tensor::new(&[code], &self.device)?)?;
            sum_embed = (sum_embed + embed)?;
        }

        let text_contrib = if step < state.trailing_len {
            state.trailing_text_hidden.squeeze(0)?.narrow(0, step, 1)?
        } else {
            state.tts_pad_embed.squeeze(0)?
        };
        let next_input = (sum_embed + text_contrib)?.unsqueeze(0)?;

        let pos_offset = state.prefill_len + step;
        let hs = self.talker.forward_embeds(&next_input, None, pos_offset)?;
        state.past_hidden = hs.narrow(1, hs.dim(1)? - 1, 1)?;
        state.step += 1;

        Ok(Some(frame_codes))
    }

    /// Initialize voice-clone conditioning without generating codec frames.
    /// Reference embeddings and target text share one causal prefill; callers
    /// advance the returned request state with `generate_one_frame`.
    pub fn prepare_voice_clone(
        &mut self,
        text_token_ids: &[u32],
        ref_token_ids: &[u32],
        ref_codes: &Tensor,
        spk_embed: &Tensor,
        language: &str,
        opts: &SpeechOptions,
    ) -> Result<StreamingState> {
        self.clear_kv_cache();

        // ── Phase 1: Build prefill (9 positions) ───────────────────────
        let (prefill_embeds, tts_pad_embed) = self.talker.build_voice_clone_prefill(
            spk_embed,
            language,
            self.config.tts_bos_token_id,
            self.config.tts_pad_token_id,
            &self.device,
            self.dtype,
        )?;

        // ── Phase 2: Build ICL prompt ──────────────────────────────────
        // Sum reference codec embeddings across all codebook groups
        let ref_codes_u32 = ref_codes.to_dtype(DType::U32)?;
        let num_groups = ref_codes.dim(1)?;
        let mut ref_codec_sum = self
            .talker
            .codec_embedding
            .forward(&ref_codes_u32.narrow(1, 0, 1)?.squeeze(1)?.contiguous()?)?
            .unsqueeze(0)?; // [1, T_ref, D]
        for g in 1..num_groups {
            let g_codes = ref_codes_u32.narrow(1, g, 1)?.squeeze(1)?.contiguous()?;
            let g_embed = if g - 1 < self.talker.code_predictor.codec_embeddings.len() {
                self.talker.code_predictor.codec_embeddings[g - 1].forward(&g_codes)?
            } else {
                self.talker.codec_embedding.forward(&g_codes)?
            };
            ref_codec_sum = (ref_codec_sum + g_embed.unsqueeze(0)?)?;
        }

        let (icl_embed, trailing_text_hidden) = self.talker.build_icl_prompt(
            text_token_ids,
            ref_token_ids,
            &ref_codec_sum,
            self.config.tts_eos_token_id,
            self.config.tts_pad_token_id,
            self.dtype,
        )?;

        // ── Combined prefill: run [prefill + ICL] in a single forward pass ──
        // This matches the Python implementation which concatenates prefill and
        // ICL embeddings before calling model forward, ensuring a single unified
        // KV cache population and attention computation.
        let combined_embeds = Tensor::cat(&[&prefill_embeds, &icl_embed], 1)?;
        let mut clone_opts = opts.clone();
        clone_opts.repetition_penalty = clone_opts.repetition_penalty.max(1.05);
        self.initialize_stream(
            combined_embeds,
            trailing_text_hidden,
            tts_pad_embed,
            &clone_opts,
        )
    }
}

pub(crate) fn clone_max_frames(text_tokens: usize, opts: &SpeechOptions) -> usize {
    opts.max_new_tokens
        .min(75.max(text_tokens.saturating_mul(6)))
}
