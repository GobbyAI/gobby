use candle_core::{Device, Result, Tensor};
use candle_nn::rotary_emb::rope;

#[derive(Debug, Clone)]
pub struct RotaryEmbedding {
    /// Pre-computed cosine table with shape `[max_pos, dim/2]`.
    ///
    /// Half-width because inv-frequency pairs cover indices `0, 2, …, dim-2`.
    /// The fused `candle_nn::rotary_emb::rope()` kernel expects this format
    /// and handles the duplication internally.
    cos_table: Tensor,
    /// Pre-computed sine table with shape `[max_pos, dim/2]`. Same layout as `cos_table`.
    sin_table: Tensor,
}

impl RotaryEmbedding {
    /// Create a new rotary embedding with pre-computed cos/sin tables.
    ///
    /// # Arguments
    /// * `dim` - Head dimension; inv\_freq is computed for `dim/2` pairs
    /// * `max_pos` - Maximum sequence position (table rows)
    /// * `theta` - `RoPE` base frequency (e.g. 10\_000.0 or 1\_000\_000.0)
    /// * `device` - Device to place the tables on
    ///
    /// # Errors
    ///
    /// Returns a candle error if tensor allocation or arithmetic fails.
    #[allow(clippy::cast_possible_truncation)]
    pub fn new(dim: usize, max_pos: usize, theta: f64, device: &Device) -> Result<Self> {
        let inv: Vec<f32> = (0..dim)
            .step_by(2)
            .map(|i| (1.0_f64 / theta.powf(i as f64 / dim as f64)) as f32)
            .collect();
        let inv_freq = Tensor::new(inv.as_slice(), device)?;

        let positions: Vec<f32> = (0..max_pos).map(|i| i as f32).collect();
        let positions = Tensor::new(positions.as_slice(), device)?;

        let freqs = positions.unsqueeze(1)?.matmul(&inv_freq.unsqueeze(0)?)?;
        let cos_table = freqs.cos()?.contiguous()?;
        let sin_table = freqs.sin()?.contiguous()?;
        Ok(Self {
            cos_table,
            sin_table,
        })
    }

    /// Apply rotary position embedding to query and key tensors.
    ///
    /// Uses the fused `candle_nn::rotary_emb::rope()` kernel. Cos/sin tables are
    /// cast to `q.dtype()` automatically so callers working in BF16/F16 do not
    /// need an explicit dtype conversion.
    ///
    /// # Arguments
    /// * `q` - Query tensor `[batch, n_heads, seq_len, head_dim]`
    /// * `k` - Key tensor `[batch, n_kv_heads, seq_len, head_dim]`
    /// * `start_pos` - Starting position index into the cos/sin tables
    /// * `seq_len` - Number of positions to apply
    ///
    /// # Errors
    ///
    /// Returns a candle error if shapes are incompatible or `start_pos + seq_len`
    /// exceeds `max_pos`.
    pub fn apply(
        &self,
        q: &Tensor,
        k: &Tensor,
        start_pos: usize,
        seq_len: usize,
    ) -> Result<(Tensor, Tensor)> {
        let (cos, sin) = self.forward(start_pos, seq_len)?;
        let cos = cos.to_dtype(q.dtype())?;
        let sin = sin.to_dtype(q.dtype())?;
        let q = rope(&q.contiguous()?, &cos, &sin)?;
        let k = rope(&k.contiguous()?, &cos, &sin)?;
        Ok((q, k))
    }

    /// Return cos/sin slices for positions `[start_pos..start_pos + seq_len]`.
    ///
    /// Both `narrow()` calls are zero-copy views over the pre-computed tables.
    ///
    /// # Errors
    ///
    /// Returns a candle error if `start_pos + seq_len` exceeds `max_pos`.
    pub fn forward(&self, start_pos: usize, seq_len: usize) -> Result<(Tensor, Tensor)> {
        let cos = self.cos_table.narrow(0, start_pos, seq_len)?;
        let sin = self.sin_table.narrow(0, start_pos, seq_len)?;
        Ok((cos, sin))
    }
}
