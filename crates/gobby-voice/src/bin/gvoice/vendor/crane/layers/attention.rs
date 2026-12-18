//! Shared grouped-query attention (`GqaAttention`) for standard causal transformer decoders.
//!
//! Implements the core pre-norm GQA pattern used across Qwen3-TTS, Qwen2.5, and related models.
//!
//! # Weight names
//!
//! The [`VarBuilder`] passed to [`GqaAttention::new`] is expected to hold:
//! - `q_proj.weight` (and `q_proj.bias` when `cfg.qkv_bias = true`)
//! - `k_proj.weight` (and `k_proj.bias` when `cfg.qkv_bias = true`)
//! - `v_proj.weight` (and `v_proj.bias` when `cfg.qkv_bias = true`)
//! - `o_proj.weight` (and `o_proj.bias` when `cfg.o_bias = true`)
//! - `q_norm.weight` and `k_norm.weight` (only when `cfg.use_qk_norm = true`)
//!
//! These names match the safetensors checkpoint layout for Qwen3-TTS and Qwen2.5.

use candle_core::{D, DType, Module, Result, Tensor};
use candle_nn::VarBuilder;
use candle_nn::attention::AttnMask;

use super::super::repeat_kv::repeat_kv;
use super::flash_attn::dispatch_flash_attn;
use super::kv_cache;
use candle_nn::{Linear, RmsNorm, linear_b};

/// Configuration for [`GqaAttention`].
///
/// All dimension and feature-flag information needed to construct the layer.
/// Causality is enforced by the caller via `attention_mask`, not by the
/// attention layer itself.
#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone, Copy)]
pub struct AttentionConfig {
    /// Hidden dimension — input and output size of the attention layer.
    pub dim: usize,
    /// Number of query heads.
    pub n_heads: usize,
    /// Number of key/value heads. Must evenly divide `n_heads`.
    pub n_kv_heads: usize,
    /// Dimension of each attention head (`dim / n_heads` for most models).
    pub head_dim: usize,
    /// Whether Q, K, V projections include a bias term.
    pub qkv_bias: bool,
    /// Whether the output projection includes a bias term.
    pub o_bias: bool,
    /// Whether to apply per-head RMS normalization to Q and K after reshaping.
    pub use_qk_norm: bool,
    /// Epsilon for RMS normalizations. Used by QK-norm (when `use_qk_norm =
    /// true`) and by [`TransformerBlock`] for the block's input and
    /// post-attention layer norms.
    pub norm_eps: f64,
}

/// Grouped-query attention with an accumulated KV cache.
///
/// See the [module documentation](self) for the full forward-pass description
/// and the expected weight-name layout.
///
/// Call [`GqaAttention::clear_kv_cache`] between independent sequences.
#[derive(Debug)]
pub struct GqaAttention {
    q_proj: Linear,
    k_proj: Linear,
    v_proj: Linear,
    o_proj: Linear,
    q_norm: Option<RmsNorm>,
    k_norm: Option<RmsNorm>,
    cfg: AttentionConfig,
    /// Precomputed `cfg.n_heads / cfg.n_kv_heads`.
    n_kv_groups: usize,
    kv_cache: Option<(Tensor, Tensor)>,
    /// Number of valid (filled) positions in `kv_cache`'s pre-allocated buffer.
    cache_seq_len: usize,
}

impl Clone for GqaAttention {
    /// Clone the layer with the KV cache reset to empty.
    ///
    /// Projection weights and norms are cloned as-is, but the accumulated KV
    /// cache is **not** carried over — the clone starts with a fresh cache.
    /// This prevents an accidental deep-copy of potentially large cached tensors.
    fn clone(&self) -> Self {
        Self {
            q_proj: self.q_proj.clone(),
            k_proj: self.k_proj.clone(),
            v_proj: self.v_proj.clone(),
            o_proj: self.o_proj.clone(),
            q_norm: self.q_norm.clone(),
            k_norm: self.k_norm.clone(),
            cfg: self.cfg,
            n_kv_groups: self.n_kv_groups,
            kv_cache: None,
            cache_seq_len: 0,
        }
    }
}

impl GqaAttention {
    /// Create a new `GqaAttention` layer.
    ///
    /// # Arguments
    ///
    /// * `cfg` — Configuration controlling dimensions, bias, `RoPE`, and QK-norm.
    /// * `vb` — [`VarBuilder`] scoped to this layer. Loads the weights listed in
    ///   the [module documentation](self).
    ///
    /// # Errors
    ///
    /// Returns a candle error if `cfg.n_heads` is not divisible by `cfg.n_kv_heads`,
    /// or if any weight-loading operation fails.
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(cfg: AttentionConfig, vb: VarBuilder) -> Result<Self> {
        if !cfg.n_heads.is_multiple_of(cfg.n_kv_heads) {
            candle_core::bail!(
                "n_heads ({}) must be divisible by n_kv_heads ({})",
                cfg.n_heads,
                cfg.n_kv_heads
            );
        }
        let q_proj = linear_b(
            cfg.dim,
            cfg.n_heads * cfg.head_dim,
            cfg.qkv_bias,
            vb.pp("q_proj"),
        )?;
        let k_proj = linear_b(
            cfg.dim,
            cfg.n_kv_heads * cfg.head_dim,
            cfg.qkv_bias,
            vb.pp("k_proj"),
        )?;
        let v_proj = linear_b(
            cfg.dim,
            cfg.n_kv_heads * cfg.head_dim,
            cfg.qkv_bias,
            vb.pp("v_proj"),
        )?;
        let o_proj = linear_b(
            cfg.n_heads * cfg.head_dim,
            cfg.dim,
            cfg.o_bias,
            vb.pp("o_proj"),
        )?;
        let (q_norm, k_norm) = if cfg.use_qk_norm {
            (
                Some(candle_nn::rms_norm(
                    cfg.head_dim,
                    cfg.norm_eps,
                    vb.pp("q_norm"),
                )?),
                Some(candle_nn::rms_norm(
                    cfg.head_dim,
                    cfg.norm_eps,
                    vb.pp("k_norm"),
                )?),
            )
        } else {
            (None, None)
        };
        Ok(Self {
            q_proj,
            k_proj,
            v_proj,
            o_proj,
            q_norm,
            k_norm,
            n_kv_groups: cfg.n_heads / cfg.n_kv_heads,
            cfg,
            kv_cache: None,
            cache_seq_len: 0,
        })
    }

    /// Run grouped-query attention on `hidden_states`.
    ///
    /// # Arguments
    ///
    /// * `hidden_states` — Input tensor of shape `[batch, seq_len, dim]`.
    /// * `cos_sin` — Pre-computed `RoPE` tables `(cos, sin)`, each of shape
    ///   `[seq_len, head_dim / 2]`. The tables are cast to the query dtype internally.
    /// * `attention_mask` — Optional additive mask broadcastable to
    ///   `[batch, n_heads, q_seq_len, kv_seq_len]`. Set blocked positions to
    ///   `f32::NEG_INFINITY` (or a sufficiently large negative value) to prevent
    ///   attention flow. During single-token decode (`q_seq_len == 1`), the
    ///   mask's head dimension must be `1` (i.e. must not vary per head) —
    ///   the decode fast paths broadcast one mask row across all heads.
    ///
    /// # Returns
    ///
    /// A tensor of shape `[batch, seq_len, dim]` — the attended and projected output.
    ///
    /// # Errors
    ///
    /// Returns a candle error if any tensor operation fails.
    pub fn forward(
        &mut self,
        hidden_states: &Tensor,
        (cos, sin): (&Tensor, &Tensor),
        attention_mask: Option<&Tensor>,
    ) -> Result<Tensor> {
        let (b_sz, q_seq_len, _) = hidden_states.dims3()?;

        // 1. Project Q, K, V
        let q = self.q_proj.forward(hidden_states)?;
        let k = self.k_proj.forward(hidden_states)?;
        let v = self.v_proj.forward(hidden_states)?;

        // 2. Reshape to [batch, heads, q_seq_len, head_dim]
        let q = q
            .reshape((b_sz, q_seq_len, self.cfg.n_heads, self.cfg.head_dim))?
            .transpose(1, 2)?;
        let k = k
            .reshape((b_sz, q_seq_len, self.cfg.n_kv_heads, self.cfg.head_dim))?
            .transpose(1, 2)?;
        let v = v
            .reshape((b_sz, q_seq_len, self.cfg.n_kv_heads, self.cfg.head_dim))?
            .transpose(1, 2)?;

        // 3. Optional per-head QK-norm (RMS norm applied to the head_dim dimension)
        let q = match &self.q_norm {
            Some(norm) => norm.forward(&q)?,
            None => q,
        };
        let k = match &self.k_norm {
            Some(norm) => norm.forward(&k)?,
            None => k,
        };

        // 4. Apply the half-split rotation used by the Base checkpoint.
        let cos = cos.to_dtype(q.dtype())?;
        let sin = sin.to_dtype(q.dtype())?;
        let q = candle_nn::rotary_emb::rope(&q.contiguous()?, &cos, &sin)?;
        let k = candle_nn::rotary_emb::rope(&k.contiguous()?, &cos, &sin)?;

        // 5. KV cache: pre-allocated buffer with in-place `slice_set` writes
        let (k, v) = self.update_kv_cache(&k, &v)?;

        // 6. Scaled dot-product attention
        let n_rep = self.n_kv_groups;
        let scale = 1.0 / (self.cfg.head_dim as f64).sqrt();
        // 1/sqrt(head_dim) is always small and positive; f64->f32 here only
        // drops precision flash_attn's own f32 accumulator would discard anyway.
        #[allow(clippy::cast_possible_truncation)]
        let scale_f32 = scale as f32;

        if q_seq_len == 1 && b_sz == 1 && q.device().is_cpu() {
            // ── Fused flash attention for decode (seq_len=1), CPU only ──
            // candle's cpu_flash kernel streams K/V with online softmax
            // (O(head_dim) working set instead of materializing an O(S)
            // scores tensor 3 times), and handles GQA natively via integer
            // division — no K/V repeat needed. b_sz == 1 only: candle's
            // flash_attn hard-errors for B>1 with an explicit Mask tensor
            // (only Causal/None are allowed).
            return self.flash_attn_decode(&q, &k, &v, attention_mask, scale_f32, b_sz);
        }

        // No unconditional flash-attn prefill fast path here: unlike the
        // qwen3-specific model (always a causal decoder), `GqaAttention` is
        // documented to leave causality entirely up to the caller's
        // `attention_mask` — `None` means full (non-causal) attention, as
        // used by Voxtral's bidirectional `AcousticTransformer`. Guessing
        // `AttnMask::Causal` whenever the mask is absent would silently
        // break that contract for any single-sequence CPU caller.

        if n_rep > 1 && q_seq_len == 1 {
            // ── GQA-grouped SDPA for decode (seq_len=1), GPU fallback ──
            // Reshape Q to group queries with their KV head instead of
            // repeating K/V n_rep times.
            let q_g = (q.reshape((b_sz, self.cfg.n_kv_heads, n_rep, self.cfg.head_dim))? * scale)?;
            let k_t = k.transpose(2, 3)?;
            let attn_weights = q_g.matmul(&k_t)?;
            let attn_weights = match attention_mask {
                Some(mask) => attn_weights.broadcast_add(mask)?,
                None => attn_weights,
            };
            let attn_weights = candle_nn::ops::softmax_last_dim(&attn_weights)?;
            let attn_output = attn_weights.matmul(&v)?;

            // [B, n_kv_heads, n_rep, D] → [B, 1, H*D]; flattening (n_kv_heads,
            // n_rep, D) matches (H, D) since H = n_kv_heads * n_rep.
            let attn_output =
                attn_output.reshape((b_sz, 1, self.cfg.n_heads * self.cfg.head_dim))?;
            return self.o_proj.forward(&attn_output);
        }

        // ── Standard SDPA for prefill or when n_rep == 1 ──
        // Softmax in F32 for numerical stability.
        let k = repeat_kv(k, n_rep)?.contiguous()?;
        let v = repeat_kv(v, n_rep)?.contiguous()?;
        // Q may be non-contiguous after transpose(1,2) when RoPE was not applied.
        let q = q.contiguous()?;
        let attn_weights = (q.matmul(&k.transpose(D::Minus1, D::Minus2)?)? * scale)?;
        let attn_weights = match attention_mask {
            Some(mask) => attn_weights.broadcast_add(mask)?,
            None => attn_weights,
        };
        let input_dtype = attn_weights.dtype();
        let attn_weights = candle_nn::ops::softmax_last_dim(&attn_weights.to_dtype(DType::F32)?)?
            .to_dtype(input_dtype)?;
        let attn_output = attn_weights.matmul(&v)?;

        // 7. Reassemble heads and project back to the hidden dimension
        let attn_output =
            attn_output
                .transpose(1, 2)?
                .contiguous()?
                .reshape((b_sz, q_seq_len, ()))?;
        self.o_proj.forward(&attn_output)
    }

    /// Clear the accumulated KV cache.
    ///
    /// Must be called between independent sequences to avoid stale context
    /// contaminating the next sequence.
    pub fn clear_kv_cache(&mut self) {
        self.kv_cache = None;
        self.cache_seq_len = 0;
    }

    /// Update the pre-allocated KV cache with new K,V tensors.
    ///
    /// Uses `slice_set` for O(1) in-place writes when the buffer has room.
    /// Falls back to cat + reallocate when the buffer is full.
    fn update_kv_cache(&mut self, k: &Tensor, v: &Tensor) -> Result<(Tensor, Tensor)> {
        let cache = self.kv_cache.take();
        let prev_seq_len = std::mem::replace(&mut self.cache_seq_len, 0);
        let update = kv_cache::update_kv_cache(cache, prev_seq_len, k, v)?;
        self.kv_cache = Some(update.buffer);
        self.cache_seq_len = update.seq_len;
        Ok((update.k, update.v))
    }

    /// Fused flash-attention decode path: `q_seq_len == 1`, `b_sz == 1`, CPU only.
    ///
    /// `q`, `k`, `v` are in `[batch, heads, seq, head_dim]` layout. See the
    /// call site in [`Self::forward`] for why this path is gated the way it is.
    fn flash_attn_decode(
        &self,
        q: &Tensor,
        k: &Tensor,
        v: &Tensor,
        attention_mask: Option<&Tensor>,
        scale_f32: f32,
        b_sz: usize,
    ) -> Result<Tensor> {
        // Non-contiguous is fine — the decode kernel indexes by stride.
        let q_bshd = q.transpose(1, 2)?;
        let k_bshd = k.transpose(1, 2)?;
        let v_bshd = v.transpose(1, 2)?;

        let mask = match attention_mask {
            Some(mask) => {
                debug_assert!(
                    mask.dim(1).is_ok_and(|d| d == 1),
                    "CPU flash-attn decode broadcasts one mask row across all heads; \
                     a mask with head dim != 1 would be silently misapplied"
                );
                // AttnMask::Mask takes ownership; Tensor is Arc-backed, so
                // this is a refcount bump, not a data copy.
                AttnMask::Mask(mask.clone())
            }
            None => AttnMask::None,
        };

        let attn_output = dispatch_flash_attn(&q_bshd, &k_bshd, &v_bshd, scale_f32, mask)?;
        // Cast back from F32 before `o_proj` — see `dispatch_flash_attn`'s doc.
        let attn_output = attn_output.to_dtype(q.dtype())?;

        // flash_attn output is BHSD [B, H, 1, D] → [B, 1, H*D].
        let attn_output = attn_output
            .reshape((b_sz, self.cfg.n_heads, self.cfg.head_dim))?
            .reshape((b_sz, 1, self.cfg.n_heads * self.cfg.head_dim))?;
        self.o_proj.forward(&attn_output)
    }
}
