//! F32 CPU flash attention for the Base model.

use candle_core::{DType, Result, Tensor};
use candle_nn::attention::{AttnMask, flash_attn};

/// CPU only: candle's `flash_attn` kernels read `Storage::Cpu` directly and
/// error on any other device, so callers must gate on `q.device().is_cpu()`
/// and fall back to a matmul-based SDPA on GPU.
///
/// # Errors
///
/// Returns an error if `q`'s dtype differs from F32, or if the
/// underlying `flash_attn` kernel fails (e.g. non-CPU storage, shape
/// mismatch).
///
pub fn dispatch_flash_attn(
    q: &Tensor,
    k: &Tensor,
    v: &Tensor,
    scale: f32,
    mask: AttnMask,
) -> Result<Tensor> {
    match q.dtype() {
        DType::F32 => flash_attn::<f32>(q, k, v, scale, mask, None, None),
        dt => candle_core::bail!("flash_attn: unsupported dtype {dt:?}"),
    }
}
