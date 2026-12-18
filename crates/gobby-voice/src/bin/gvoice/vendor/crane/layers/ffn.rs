use candle_core::{D, Result, Tensor};
use candle_nn::{Activation, Module, VarBuilder};

use candle_nn::{Linear, linear_no_bias};

/// `SwiGLU` feed-forward network with merged gate/up projection.
///
/// Computes `activation(x @ gate) * (x @ up) @ down` with a single fused
/// matmul for the gate+up path.
#[derive(Debug, Clone)]
pub struct SwiGluFfn {
    gate_up_proj: Linear,
    down_proj: Linear,
    intermediate_size: usize,
    activation: Activation,
}

impl SwiGluFfn {
    /// Create a `SwiGLU` FFN: `activation(x @ gate_proj) * (x @ up_proj) @ down_proj`.
    ///
    /// Gate and up weights are merged into a single `[2*intermediate_size, hidden_size]`
    /// matrix at construction time, enabling a single matmul per forward pass and the
    /// `fused_silu_mul` CUDA kernel when the activation is `Silu`.
    ///
    /// # Arguments
    /// * `hidden_size` - Input and output dimension
    /// * `intermediate_size` - Intermediate (gate/up output) dimension
    /// * `activation` - Activation applied to the gate branch (e.g. `Activation::Silu`)
    /// * `vb` - `VarBuilder` scoped to this layer; loads weights at `gate_proj`, `up_proj`, `down_proj`
    ///
    /// # Errors
    ///
    /// Returns a candle error if weight loading fails.
    // VarBuilder::pp() consumes self, so it must be taken by value.
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        hidden_size: usize,
        intermediate_size: usize,
        activation: Activation,
        vb: VarBuilder,
    ) -> Result<Self> {
        let gate_proj = linear_no_bias(hidden_size, intermediate_size, vb.pp("gate_proj"))?;
        let up_proj = linear_no_bias(hidden_size, intermediate_size, vb.pp("up_proj"))?;
        let gate_up_w = Tensor::cat(&[gate_proj.weight(), up_proj.weight()], 0)?;
        // gate_proj and up_proj are dropped here — their memory is freed.
        let gate_up_proj = Linear::new(gate_up_w, None);
        let down_proj = linear_no_bias(intermediate_size, hidden_size, vb.pp("down_proj"))?;
        Ok(Self {
            gate_up_proj,
            down_proj,
            intermediate_size,
            activation,
        })
    }
}

impl Module for SwiGluFfn {
    /// Compute `activation(x @ gate) * (x @ up) @ down`.
    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let gu = x.apply(&self.gate_up_proj)?;

        let gate = gu.narrow(D::Minus1, 0, self.intermediate_size)?;
        let up = gu.narrow(D::Minus1, self.intermediate_size, self.intermediate_size)?;
        let gate = gate.apply(&self.activation)?;
        (gate * up)?.apply(&self.down_proj)
    }
}
