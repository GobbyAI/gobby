//! Shared pre-norm transformer decoder block (`TransformerBlock`).
//!
//! Combines [`GqaAttention`] and [`SwiGluFfn`] with two [`RmsNorm`] layers into
//! the standard pre-norm decoder pattern used across Qwen3-TTS and Qwen2.5.
//!
//! # Forward pass
//!
//! ```text
//! residual = x
//! x = input_layernorm(x)
//! x = self_attn(x, cos_sin, mask)
//! x = residual + x
//! residual = x
//! x = post_attention_layernorm(x)
//! x = mlp(x)
//! x = residual + x
//! ```
//!
//! # Weight names
//!
//! The [`VarBuilder`] passed to [`TransformerBlock::new`] is expected to hold:
//! - `self_attn.{q,k,v,o}_proj.weight` (and bias variants based on [`AttentionConfig`])
//! - `self_attn.{q,k}_norm.weight` (only when `cfg.use_qk_norm = true`)
//! - `mlp.{gate,up,down}_proj.weight`
//! - `input_layernorm.weight`
//! - `post_attention_layernorm.weight`
//!
//! These names match the safetensors checkpoint layout for Qwen3-TTS and Qwen2.5.

use candle_core::{Module, Result, Tensor};
use candle_nn::{Activation, VarBuilder};

use candle_nn::RmsNorm;

use super::attention::{AttentionConfig, GqaAttention};
use super::ffn::SwiGluFfn;

/// Pre-norm transformer decoder block combining attention and FFN.
///
/// See the [module documentation](self) for the full forward-pass description
/// and the expected weight-name layout.
///
/// Call [`TransformerBlock::clear_kv_cache`] between independent sequences.
#[derive(Debug)]
pub struct TransformerBlock {
    self_attn: GqaAttention,
    ffn: SwiGluFfn,
    input_norm: RmsNorm,
    post_attn_norm: RmsNorm,
}

impl Clone for TransformerBlock {
    /// Clone the block with the KV cache reset to empty.
    ///
    /// Weights and norms are cloned as-is, but the accumulated KV cache is
    /// **not** carried over — the clone starts with a fresh cache. This
    /// prevents an accidental deep-copy of potentially large cached tensors.
    /// See also [`GqaAttention`]'s `Clone` implementation.
    fn clone(&self) -> Self {
        Self {
            self_attn: self.self_attn.clone(),
            ffn: self.ffn.clone(),
            input_norm: self.input_norm.clone(),
            post_attn_norm: self.post_attn_norm.clone(),
        }
    }
}

impl TransformerBlock {
    /// Create a new `TransformerBlock`.
    ///
    /// # Arguments
    ///
    /// * `cfg` — Attention configuration controlling dimensions, bias, `RoPE`, and
    ///   QK-norm. The norm epsilon (`cfg.norm_eps`) is also used for the block's
    ///   layer norms.
    /// * `intermediate_size` — Hidden dimension of the FFN intermediate layer.
    /// * `activation` — Activation function for the FFN gate branch.
    /// * `vb` — [`VarBuilder`] scoped to this block. Loads the weights listed in
    ///   the [module documentation](self).
    ///
    /// # Errors
    ///
    /// Returns a candle error if any weight-loading operation fails.
    // VarBuilder::pp() consumes self, so it must be taken by value.
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        cfg: &AttentionConfig,
        intermediate_size: usize,
        activation: Activation,
        vb: VarBuilder,
    ) -> Result<Self> {
        let self_attn = GqaAttention::new(*cfg, vb.pp("self_attn"))?;
        let ffn = SwiGluFfn::new(cfg.dim, intermediate_size, activation, vb.pp("mlp"))?;
        let input_norm = candle_nn::rms_norm(cfg.dim, cfg.norm_eps, vb.pp("input_layernorm"))?;
        let post_attn_norm =
            candle_nn::rms_norm(cfg.dim, cfg.norm_eps, vb.pp("post_attention_layernorm"))?;
        Ok(Self {
            self_attn,
            ffn,
            input_norm,
            post_attn_norm,
        })
    }

    /// Run the pre-norm transformer block.
    ///
    /// # Arguments
    ///
    /// * `hidden_states` — Input tensor of shape `[batch, seq_len, dim]`.
    /// * `cos_sin` — Pre-computed `RoPE` tables `(cos, sin)`.
    /// * `attention_mask` — Optional additive causal attention mask broadcastable to
    ///   `[batch, n_heads, q_seq_len, kv_seq_len]`.
    ///
    /// # Returns
    ///
    /// Output tensor of shape `[batch, seq_len, dim]`.
    ///
    /// # Errors
    ///
    /// Returns a candle error if a tensor operation fails.
    pub fn forward(
        &mut self,
        hidden_states: &Tensor,
        cos_sin: (&Tensor, &Tensor),
        attention_mask: Option<&Tensor>,
    ) -> Result<Tensor> {
        let residual = hidden_states;
        let hidden_states = self.input_norm.forward(hidden_states)?;
        let hidden_states = self
            .self_attn
            .forward(&hidden_states, cos_sin, attention_mask)?;
        let hidden_states = (residual + hidden_states)?;

        let residual = &hidden_states;
        let hidden_states = self.post_attn_norm.forward(&hidden_states)?;
        let hidden_states = self.ffn.forward(&hidden_states)?;
        residual + hidden_states
    }

    /// Clear the accumulated KV cache.
    ///
    /// Must be called between independent sequences to avoid stale context
    /// contaminating the next sequence.
    pub fn clear_kv_cache(&mut self) {
        self.self_attn.clear_kv_cache();
    }
}
