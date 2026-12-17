//! Talker transformer and residual codebook predictor.
use super::super::layers::attention::AttentionConfig;
use super::super::layers::rotary::RotaryEmbedding;
use super::super::layers::transformer::TransformerBlock;
use super::config::{CodePredictorConfig, TalkerConfig};
use candle_core::{DType, Device, Module, Result, Tensor};
use candle_nn::{Embedding, Linear, RmsNorm, VarBuilder, linear, linear_no_bias};

// ── Resize MLP (text_projection) ────────────────────────────────────────

struct ResizeMlp {
    fc1: Linear,
    fc2: Linear,
}

impl ResizeMlp {
    fn new(
        input_size: usize,
        intermediate_size: usize,
        output_size: usize,
        vb: &VarBuilder,
    ) -> Result<Self> {
        Ok(Self {
            fc1: linear(input_size, intermediate_size, vb.pp("linear_fc1"))?,
            fc2: linear(intermediate_size, output_size, vb.pp("linear_fc2"))?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let x = candle_nn::Activation::Silu.forward(&self.fc1.forward(x)?)?;
        self.fc2.forward(&x)
    }
}

// ═══════════════════════════════════════════════════════════════════════
//  Code Predictor (sub-talker)
// ═══════════════════════════════════════════════════════════════════════

/// The code predictor predicts codebook groups 1..N-1 given the talker hidden
/// state and previously predicted codes.
pub struct CodePredictor {
    /// Embeddings per code group: codec_embedding[i] for group i+1
    pub(super) codec_embeddings: Vec<Embedding>,
    layers: Vec<TransformerBlock>,
    norm: RmsNorm,
    /// Linear heads per code group: lm_head[i] for group i+1
    lm_heads: Vec<Linear>,
    /// Projection from talker hidden → code predictor hidden (if sizes differ)
    small_to_mtp_projection: Option<Linear>,
    rotary_emb: RotaryEmbedding,
    #[allow(dead_code)]
    config: CodePredictorConfig,
    num_code_groups: usize,
}

impl CodePredictor {
    pub fn new(
        config: &CodePredictorConfig,
        talker_hidden_size: usize,
        vb: &VarBuilder,
    ) -> Result<Self> {
        let n = config.num_code_groups - 1;

        let mut codec_embeddings = Vec::with_capacity(n);
        let model_vb = vb.pp("model");
        for i in 0..n {
            codec_embeddings.push(candle_nn::embedding(
                config.vocab_size,
                talker_hidden_size,
                model_vb.pp("codec_embedding").pp(i),
            )?);
        }

        let mut layers = Vec::with_capacity(config.num_hidden_layers);
        for i in 0..config.num_hidden_layers {
            let attn_cfg = AttentionConfig {
                dim: config.hidden_size,
                n_heads: config.num_attention_heads,
                n_kv_heads: config.num_key_value_heads,
                head_dim: config.head_dim,
                qkv_bias: config.attention_bias,
                o_bias: config.attention_bias,
                use_qk_norm: true,
                norm_eps: config.rms_norm_eps,
            };
            layers.push(TransformerBlock::new(
                &attn_cfg,
                config.intermediate_size,
                candle_nn::Activation::Silu,
                model_vb.pp("layers").pp(i),
            )?);
        }
        let norm =
            candle_nn::rms_norm(config.hidden_size, config.rms_norm_eps, model_vb.pp("norm"))?;

        let mut lm_heads = Vec::with_capacity(n);
        for i in 0..n {
            lm_heads.push(linear_no_bias(
                config.hidden_size,
                config.vocab_size,
                vb.pp("lm_head").pp(i),
            )?);
        }

        let small_to_mtp_projection = if talker_hidden_size != config.hidden_size {
            Some(linear(
                talker_hidden_size,
                config.hidden_size,
                vb.pp("small_to_mtp_projection"),
            )?)
        } else {
            None
        };

        let rotary_emb = RotaryEmbedding::new(
            config.head_dim,
            config.max_position_embeddings,
            config.rope_theta,
            model_vb.device(),
        )?;

        Ok(Self {
            codec_embeddings,
            layers,
            norm,
            lm_heads,
            small_to_mtp_projection,
            rotary_emb,
            config: config.clone(),
            num_code_groups: config.num_code_groups,
        })
    }

    /// Given the talker hidden state and the first codebook token, predict the
    /// remaining `num_code_groups - 1` codebook tokens using argmax (greedy).
    pub fn predict(
        &mut self,
        talker_hidden: &Tensor,
        first_code: u32,
        codec_embedding: &Embedding,
        device: &Device,
        temperature: f64,
        top_p: Option<f64>,
    ) -> Result<Vec<u32>> {
        fn as_btd(x: &Tensor) -> Result<Tensor> {
            match x.dims().len() {
                1 => x.unsqueeze(0)?.unsqueeze(0),
                2 => x.unsqueeze(1),
                3 => Ok(x.clone()),
                n => candle_core::bail!(
                    "Unexpected hidden rank in code predictor: {n} ({:?})",
                    x.dims()
                ),
            }
        }

        self.clear_kv_cache();
        let n_groups = self.num_code_groups - 1;
        let mut codes = Vec::with_capacity(n_groups);

        // Sampling for code predictor (subtalker) — matches Python defaults:
        //   subtalker_dosample=True, subtalker_temperature=0.9,
        //   subtalker_top_k=50, subtalker_top_p=1.0
        let mut logits_processor = candle_transformers::generation::LogitsProcessor::from_sampling(
            42,
            candle_transformers::generation::Sampling::TopKThenTopP {
                k: 50,
                p: top_p.unwrap_or(1.0),
                temperature,
            },
        );

        // Build initial input: [talker_hidden, embed(first_code)]
        let first_embed = as_btd(&codec_embedding.forward(&Tensor::new(&[first_code], device)?)?)?;
        let hidden = as_btd(talker_hidden)?;
        let inputs_embeds = Tensor::cat(&[&hidden, &first_embed], 1)?; // [1, 2, D]

        // Project if needed
        let inputs_embeds = match &self.small_to_mtp_projection {
            Some(proj) => proj.forward(&inputs_embeds)?,
            None => inputs_embeds,
        };

        let seq_len = inputs_embeds.dim(1)?;
        let (cos, sin) = self.rotary_emb.forward(0, seq_len)?;

        // Build causal mask for the 2-token prefill
        let causal_mask = if seq_len > 1 {
            let mut mask_data = vec![0f32; seq_len * seq_len];
            for i in 0..seq_len {
                for j in (i + 1)..seq_len {
                    mask_data[i * seq_len + j] = f32::NEG_INFINITY;
                }
            }
            let mask = Tensor::new(mask_data.as_slice(), device)?
                .reshape((1, 1, seq_len, seq_len))?
                .to_dtype(inputs_embeds.dtype())?;
            Some(mask)
        } else {
            None
        };

        // Forward through layers
        let mut hidden_states = inputs_embeds;
        for layer in &mut self.layers {
            hidden_states = layer.forward(&hidden_states, (&cos, &sin), causal_mask.as_ref())?;
        }
        hidden_states = self.norm.forward(&hidden_states)?;

        // First head prediction (sampling)
        let logits = self.lm_heads[0].forward(&hidden_states.narrow(1, seq_len - 1, 1)?)?;
        let logits_f32 = logits.flatten_all()?.to_dtype(candle_core::DType::F32)?;
        let next_token = logits_processor.sample(&logits_f32)?;
        codes.push(next_token);

        // Remaining groups (sampling)
        for g in 1..n_groups {
            let embed = as_btd(
                &self.codec_embeddings[g - 1].forward(&Tensor::new(&[codes[g - 1]], device)?)?,
            )?;
            let embed = match &self.small_to_mtp_projection {
                Some(proj) => proj.forward(&embed)?,
                None => embed,
            };
            let total = seq_len + g;
            let (cos, sin) = self.rotary_emb.forward(total - 1, 1)?;

            let mut hs = embed;
            for layer in &mut self.layers {
                hs = layer.forward(&hs, (&cos, &sin), None)?;
            }
            hs = self.norm.forward(&hs)?;
            let logits = self.lm_heads[g].forward(&hs)?;
            let logits_f32 = logits.flatten_all()?.to_dtype(candle_core::DType::F32)?;
            let next_token = logits_processor.sample(&logits_f32)?;
            codes.push(next_token);
        }

        self.clear_kv_cache();
        Ok(codes)
    }

    fn clear_kv_cache(&mut self) {
        for layer in &mut self.layers {
            layer.clear_kv_cache();
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════
//  Talker Model
// ═══════════════════════════════════════════════════════════════════════

/// The main talker transformer that generates speech codec tokens.
pub struct TalkerModel {
    /// Codec token embedding (all codebook groups share this for first-token input)
    pub(super) codec_embedding: Embedding,
    /// Text token embedding (shared Qwen text vocab)
    text_embedding: Embedding,
    /// Text → talker hidden projection
    text_projection: ResizeMlp,
    layers: Vec<TransformerBlock>,
    norm: RmsNorm,
    /// Head that predicts first-codebook tokens
    codec_head: Linear,
    /// Sub-talker for remaining codebook groups
    pub code_predictor: CodePredictor,
    rotary_emb: RotaryEmbedding,
    config: TalkerConfig,
}

impl TalkerModel {
    /// # Errors
    ///
    /// Returns an error if required weight tensors are missing or have
    /// mismatched shapes in `vb`.
    pub fn new(config: &TalkerConfig, vb: &VarBuilder) -> Result<Self> {
        let model_vb = vb.pp("model");

        let codec_embedding = candle_nn::embedding(
            config.vocab_size,
            config.hidden_size,
            model_vb.pp("codec_embedding"),
        )?;
        let text_embedding = candle_nn::embedding(
            config.text_vocab_size,
            config.text_hidden_size,
            model_vb.pp("text_embedding"),
        )?;
        let text_projection = ResizeMlp::new(
            config.text_hidden_size,
            config.text_hidden_size,
            config.hidden_size,
            &vb.pp("text_projection"),
        )?;

        let mut layers = Vec::with_capacity(config.num_hidden_layers);
        for i in 0..config.num_hidden_layers {
            let attn_cfg = AttentionConfig {
                dim: config.hidden_size,
                n_heads: config.num_attention_heads,
                n_kv_heads: config.num_key_value_heads,
                head_dim: config.head_dim,
                qkv_bias: config.attention_bias,
                o_bias: config.attention_bias,
                use_qk_norm: true,
                norm_eps: config.rms_norm_eps,
            };
            layers.push(TransformerBlock::new(
                &attn_cfg,
                config.intermediate_size,
                candle_nn::Activation::Silu,
                model_vb.pp("layers").pp(i),
            )?);
        }
        let norm =
            candle_nn::rms_norm(config.hidden_size, config.rms_norm_eps, model_vb.pp("norm"))?;

        let codec_head =
            linear_no_bias(config.hidden_size, config.vocab_size, vb.pp("codec_head"))?;

        let code_predictor = CodePredictor::new(
            &config.code_predictor_config,
            config.hidden_size,
            &vb.pp("code_predictor"),
        )?;

        let rotary_emb = RotaryEmbedding::new(
            config.head_dim,
            config.max_position_embeddings,
            config.rope_theta,
            model_vb.device(),
        )?;

        Ok(Self {
            codec_embedding,
            text_embedding,
            text_projection,
            layers,
            norm,
            codec_head,
            code_predictor,
            rotary_emb,
            config: config.clone(),
        })
    }

    /// Run the talker transformer forward on input embeddings.
    ///
    /// `seq_offset`: the position offset for RoPE. During prefill this is 0;
    /// during autoregressive generation step N this is `prefill_len + N`.
    pub fn forward_embeds(
        &mut self,
        inputs_embeds: &Tensor,
        attention_mask: Option<&Tensor>,
        seq_offset: usize,
    ) -> Result<Tensor> {
        let seq_len = inputs_embeds.dim(1)?;
        let (cos, sin) = self.rotary_emb.forward(seq_offset, seq_len)?;

        let mut hidden_states = inputs_embeds.clone();
        for layer in &mut self.layers {
            hidden_states = layer.forward(&hidden_states, (&cos, &sin), attention_mask)?;
        }
        self.norm.forward(&hidden_states)
    }

    /// Generate one codec token (first codebook) from the last hidden state.
    pub fn predict_first_code(&self, hidden_state: &Tensor) -> Result<Tensor> {
        self.codec_head.forward(hidden_state)
    }

    /// Build ICL voice-clone base prefill (9 positions, no first_text + codec_bos).
    ///
    /// Matches the vendor `prefill_voice_clone(icl_mode=true)`:
    ///   [role_prefix(3)] + [tts_pad/bos overlay + codec[think..pad]](6) = 9 positions
    ///
    /// The codec_bos is NOT included here — it starts the ICL prompt instead.
    ///
    /// Returns `(prefill_embeds, tts_pad_embed)`.
    pub fn build_voice_clone_prefill(
        &self,
        spk_embed: &Tensor, // [enc_dim] speaker x-vector
        language: &str,
        tts_bos_token_id: u32,
        tts_pad_token_id: u32,
        device: &Device,
        dtype: DType,
    ) -> Result<(Tensor, Tensor)> {
        let cfg = &self.config;

        // ── Role prefix: text_proj([im_start, assistant, newline]) ──
        let role_ids = Tensor::new(&[151644u32, 77091, 198], device)?;
        let role_embed = self.text_embedding.forward(&role_ids)?.unsqueeze(0)?;
        let role_embed = self.text_projection.forward(&role_embed)?; // [1, 3, D]

        // ── TTS special tokens ──
        let tts_ids = Tensor::new(&[[tts_pad_token_id, tts_bos_token_id]], device)?;
        let tts_embeds = self.text_embedding.forward(&tts_ids)?;
        let tts_proj = self.text_projection.forward(&tts_embeds)?;
        let tts_pad_embed = tts_proj.narrow(1, 0, 1)?; // [1, 1, D]
        let tts_bos_embed = tts_proj.narrow(1, 1, 1)?; // [1, 1, D]

        // ── Language ID ──
        let language_id = if language.to_lowercase() == "auto" {
            None
        } else {
            cfg.codec_language_id.get(&language.to_lowercase()).copied()
        };

        // ── Codec: [think/nothink, think_bos, (lang,) think_eos] + [spk] + [pad, bos] ──
        let mut codec_prefix_ids: Vec<u32> = Vec::new();
        if let Some(lid) = language_id {
            codec_prefix_ids.extend_from_slice(&[
                cfg.codec_think_id as u32,
                cfg.codec_think_bos_id as u32,
                lid as u32,
                cfg.codec_think_eos_id as u32,
            ]);
        } else {
            codec_prefix_ids.extend_from_slice(&[
                cfg.codec_nothink_id as u32,
                cfg.codec_think_bos_id as u32,
                cfg.codec_think_eos_id as u32,
            ]);
        }

        let codec_prefix_tensor = Tensor::new(codec_prefix_ids.as_slice(), device)?;
        let codec_prefix_embed = self
            .codec_embedding
            .forward(&codec_prefix_tensor)?
            .unsqueeze(0)?;

        let speaker = spk_embed
            .reshape((1, 1, spk_embed.elem_count()))?
            .to_dtype(codec_prefix_embed.dtype())?;

        let codec_suffix_ids =
            Tensor::new(&[cfg.codec_pad_id as u32, cfg.codec_bos_id as u32], device)?;
        let codec_suffix_embed = self
            .codec_embedding
            .forward(&codec_suffix_ids)?
            .unsqueeze(0)?;

        // Full codec: [prefix, speaker, pad, bos]
        let codec_full = Tensor::cat(&[&codec_prefix_embed, &speaker, &codec_suffix_embed], 1)?;
        let codec_total = codec_full.dim(1)?;

        // Overlay first (N-1) with tts_pad/tts_bos (skip bos — it goes in ICL prompt)
        let n_overlay = codec_total - 1;
        let n_pad = n_overlay - 1;
        let tts_overlay = Tensor::cat(
            &[
                &tts_pad_embed.expand((1, n_pad, tts_pad_embed.dim(2)?))?,
                &tts_bos_embed,
            ],
            1,
        )?; // [1, n_overlay, D]
        let codec_hidden = (tts_overlay + codec_full.narrow(1, 0, n_overlay)?)?;

        // Assemble: [role(3), codec_hidden(n_overlay)]
        let prefill = Tensor::cat(&[&role_embed, &codec_hidden], 1)?;
        let prefill = prefill.to_dtype(dtype)?;
        let tts_pad_embed = tts_pad_embed.to_dtype(dtype)?;

        Ok((prefill, tts_pad_embed))
    }

    /// Build ICL (in-context learning) prompt for voice cloning (streaming mode).
    ///
    /// Matches the official Python `generate_icl_prompt(non_streaming_mode=False)`
    /// and the vendor Rust-3 `build_icl_prompt(non_streaming=false)`:
    ///
    /// Text = text_proj([ref_text, target_text, tts_eos])
    /// Codec = codec_embed([codec_bos, ref_codec_embeds])
    ///
    /// Streaming overlay:
    ///   If text > codec → overlay first n_codec text with codec, remaining text as trailing
    ///   If text ≤ codec → pad text with tts_pad, overlay all, trailing = tts_pad
    ///
    /// Returns `(icl_embed, trailing_text_hidden)`.
    pub fn build_icl_prompt(
        &self,
        target_text_ids: &[u32],   // raw target text tokens
        ref_text_ids: &[u32],      // raw reference text tokens
        ref_codec_embeds: &Tensor, // [1, T_ref, hidden] — summed codec embeddings
        tts_eos_token_id: u32,
        tts_pad_token_id: u32,
        dtype: DType,
    ) -> Result<(Tensor, Tensor)> {
        let cfg = &self.config;
        let device = ref_codec_embeds.device();

        // Text: [ref_text, target_text, tts_eos] projected
        let mut all_text_ids: Vec<u32> = Vec::new();
        all_text_ids.extend_from_slice(ref_text_ids);
        all_text_ids.extend_from_slice(target_text_ids);
        all_text_ids.push(tts_eos_token_id);

        let text_ids_tensor = Tensor::new(all_text_ids.as_slice(), device)?.unsqueeze(0)?;
        let text_embed = self.text_embedding.forward(&text_ids_tensor)?;
        let text_embed = self.text_projection.forward(&text_embed)?; // [1, N_text, D]
        let n_text = text_embed.dim(1)?;

        // Codec: [codec_bos, ref_codec_embeds]
        let bos_id = Tensor::new(&[cfg.codec_bos_id as u32], device)?;
        let bos_embed = self.codec_embedding.forward(&bos_id)?.unsqueeze(0)?; // [1, 1, D]
        let codec_embed = Tensor::cat(&[&bos_embed, ref_codec_embeds], 1)?; // [1, n_codec, D]
        let n_codec = codec_embed.dim(1)?;

        // TTS pad embed
        let tts_pad_id = Tensor::new(&[[tts_pad_token_id]], device)?;
        let tts_pad_raw = self.text_embedding.forward(&tts_pad_id)?;
        let tts_pad_embed = self.text_projection.forward(&tts_pad_raw)?; // [1, 1, D]

        let d = tts_pad_embed.dim(2)?;
        let (icl_embed, trailing) = if n_text > n_codec {
            // Text longer: first n_codec text overlaid with codec, rest as trailing
            let text_head = text_embed.narrow(1, 0, n_codec)?;
            let icl = (&text_head + &codec_embed)?;
            let text_tail = text_embed.narrow(1, n_codec, n_text - n_codec)?;
            (icl, text_tail)
        } else {
            // Codec longer or equal: pad text with tts_pad, overlay, trailing=tts_pad
            let padded_text = if n_codec > n_text {
                let pad = tts_pad_embed.expand((1, n_codec - n_text, d))?;
                Tensor::cat(&[&text_embed, &pad], 1)?
            } else {
                text_embed
            };
            let icl = (&padded_text + &codec_embed)?;
            (icl, tts_pad_embed)
        };

        let icl_embed = icl_embed.to_dtype(dtype)?;
        let trailing = trailing.to_dtype(dtype)?;

        Ok((icl_embed, trailing))
    }

    pub fn clear_kv_cache(&mut self) {
        for layer in &mut self.layers {
            layer.clear_kv_cache();
        }
        self.code_predictor.clear_kv_cache();
    }
}
