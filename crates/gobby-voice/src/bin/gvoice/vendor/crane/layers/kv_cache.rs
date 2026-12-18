//! Pre-allocated KV cache buffer shared by [`super::attention::GqaAttention`]
//! and the qwen3-specific `Attention`.
//!
//! Backs the cache with a buffer sized `seq_len + ROOM` positions and writes
//! new K/V in place via `slice_set` — `O(new_seq_len)` per decode step instead
//! of an `O(cache_len)` `Tensor::cat` on every call. Falls back to `cat` +
//! reallocate only once the buffer's room is exhausted.

use candle_core::{Result, Tensor};

/// Headroom (in positions) added when (re)allocating, to amortize growth.
const ROOM: usize = 256;

/// Result of [`update_kv_cache`].
pub(crate) struct KvCacheUpdate {
    /// The (possibly reallocated) `(buf_k, buf_v)` buffer to store back.
    pub buffer: (Tensor, Tensor),
    /// Number of valid (filled) positions now in `buffer`.
    pub seq_len: usize,
    /// View over all cached K positions in the compute dtype.
    pub k: Tensor,
    /// View over all cached V positions in the compute dtype.
    pub v: Tensor,
}

/// Append `k`/`v` to a pre-allocated KV cache buffer.
///
/// `kv_cache` is the caller's current `(buf_k, buf_v)` buffer (`None` on the
/// first call) and `cache_seq_len` is the number of valid positions already
/// written into it. Returns the (possibly reallocated) buffer to store back,
/// the new valid length, and views over the full `k`/`v` spanning all cached
/// positions in the compute dtype.
///
/// # Errors
///
/// Returns a candle error if any tensor operation (`contiguous`, `slice_set`,
/// `narrow`, `cat`, `zeros`) fails.
pub(crate) fn update_kv_cache(
    kv_cache: Option<(Tensor, Tensor)>,
    cache_seq_len: usize,
    k: &Tensor,
    v: &Tensor,
) -> Result<KvCacheUpdate> {
    let k = k.contiguous()?;
    let v = v.contiguous()?;
    let new_seq_len = k.dim(2)?;

    let Some((buf_k, buf_v)) = kv_cache else {
        // First use — allocate buffer with extra room.
        let (batch, heads, seq, dim) = k.dims4()?;
        let buf_k = Tensor::zeros((batch, heads, seq + ROOM, dim), k.dtype(), k.device())?;
        let buf_v = Tensor::zeros((batch, heads, seq + ROOM, dim), v.dtype(), v.device())?;
        buf_k.slice_set(&k, 2, 0)?;
        buf_v.slice_set(&v, 2, 0)?;
        return Ok(KvCacheUpdate {
            buffer: (buf_k, buf_v),
            seq_len: seq,
            k,
            v,
        });
    };

    let buf_len = buf_k.dim(2)?;
    let new_total = cache_seq_len + new_seq_len;

    if new_total <= buf_len {
        // In-place write — O(new_seq_len).
        buf_k.slice_set(&k, 2, cache_seq_len)?;
        buf_v.slice_set(&v, 2, cache_seq_len)?;
        let k_view = buf_k.narrow(2, 0, new_total)?;
        let v_view = buf_v.narrow(2, 0, new_total)?;
        Ok(KvCacheUpdate {
            buffer: (buf_k, buf_v),
            seq_len: new_total,
            k: k_view,
            v: v_view,
        })
    } else {
        // Buffer overflow — grow with extra room.
        let cur_k = buf_k.narrow(2, 0, cache_seq_len)?;
        let cur_v = buf_v.narrow(2, 0, cache_seq_len)?;
        drop(buf_k);
        drop(buf_v);
        let full_k = Tensor::cat(&[&cur_k, &k], 2)?;
        let full_v = Tensor::cat(&[&cur_v, &v], 2)?;
        drop(cur_k);
        drop(cur_v);
        let total = full_k.dim(2)?;
        let (batch, heads, _, dim) = full_k.dims4()?;
        let new_buf_k = Tensor::zeros((batch, heads, total + ROOM, dim), k.dtype(), k.device())?;
        let new_buf_v = Tensor::zeros((batch, heads, total + ROOM, dim), v.dtype(), v.device())?;
        new_buf_k.slice_set(&full_k, 2, 0)?;
        new_buf_v.slice_set(&full_v, 2, 0)?;
        Ok(KvCacheUpdate {
            buffer: (new_buf_k, new_buf_v),
            seq_len: total,
            k: full_k,
            v: full_v,
        })
    }
}
