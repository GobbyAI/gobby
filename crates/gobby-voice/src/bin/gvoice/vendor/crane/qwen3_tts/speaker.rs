//! ECAPA-TDNN speaker embedding extraction.
use super::config::SpeakerEncoderConfig;
use candle_core::{Module, Result, Tensor};
use candle_nn::VarBuilder;

// ═══════════════════════════════════════════════════════════════════════
//  Speaker Encoder (ECAPA-TDNN)
// ═══════════════════════════════════════════════════════════════════════

use candle_nn::{Conv1d, Conv1dConfig};

/// Apply 1D reflect padding to a `[B, C, T]` tensor along the time dimension.
/// Uses index_select to avoid contiguity issues with narrow+flip.
fn reflect_pad_1d(x: &Tensor, pad_left: usize, pad_right: usize) -> Result<Tensor> {
    if pad_left == 0 && pad_right == 0 {
        return Ok(x.clone());
    }
    let x = &x.contiguous()?;
    let (_b, _c, t) = x.dims3()?;
    let mut indices = Vec::with_capacity(pad_left + t + pad_right);
    for i in (1..=pad_left).rev() {
        indices.push(i.min(t - 1) as i64);
    }
    for i in 0..t {
        indices.push(i as i64);
    }
    for i in 0..pad_right {
        indices.push(t.saturating_sub(2).saturating_sub(i) as i64);
    }
    let idx = Tensor::new(indices.as_slice(), x.device())?;
    x.index_select(&idx, 2)
}

/// 1D convolution with reflect padding (matches Python `padding="same", padding_mode="reflect"`).
struct ReflectConv1d {
    conv: Conv1d,
    pad_left: usize,
    pad_right: usize,
}

impl ReflectConv1d {
    fn new(
        in_c: usize,
        out_c: usize,
        kernel: usize,
        dilation: usize,
        vb: VarBuilder,
    ) -> Result<Self> {
        let total_pad = dilation * (kernel - 1);
        let pad_left = total_pad / 2;
        let pad_right = total_pad - pad_left;
        let cfg = Conv1dConfig {
            padding: 0,
            dilation,
            ..Default::default()
        };
        let conv = candle_nn::conv1d(in_c, out_c, kernel, cfg, vb)?;
        Ok(Self {
            conv,
            pad_left,
            pad_right,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let padded = reflect_pad_1d(x, self.pad_left, self.pad_right)?;
        self.conv.forward(&padded)
    }
}

/// TimeDelayNetBlock: reflect-padded Conv1d + ReLU.
struct TdnnBlock {
    conv: ReflectConv1d,
}

impl TdnnBlock {
    fn new(
        in_c: usize,
        out_c: usize,
        kernel: usize,
        dilation: usize,
        vb: &VarBuilder,
    ) -> Result<Self> {
        Ok(Self {
            conv: ReflectConv1d::new(in_c, out_c, kernel, dilation, vb.pp("conv"))?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        self.conv.forward(x)?.relu()
    }
}

/// Res2Net block (scale=8 chunks, residual accumulation).
struct Res2NetBlock {
    blocks: Vec<TdnnBlock>,
    scale: usize,
}

impl Res2NetBlock {
    fn new(
        in_c: usize,
        out_c: usize,
        scale: usize,
        kernel: usize,
        dilation: usize,
        vb: &VarBuilder,
    ) -> Result<Self> {
        let ch = in_c / scale;
        let och = out_c / scale;
        let mut blocks = Vec::with_capacity(scale - 1);
        for i in 0..(scale - 1) {
            blocks.push(TdnnBlock::new(
                ch,
                och,
                kernel,
                dilation,
                &vb.pp("blocks").pp(i),
            )?);
        }
        Ok(Self { blocks, scale })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let chunks = x.chunk(self.scale, 1)?;
        let mut outputs: Vec<Tensor> = Vec::with_capacity(self.scale);
        let mut prev: Option<Tensor> = None;
        for (i, chunk) in chunks.iter().enumerate() {
            let out = if i == 0 {
                chunk.clone()
            } else {
                let inp = match &prev {
                    Some(p) => (chunk + p)?,
                    None => chunk.clone(),
                };
                let out = self.blocks[i - 1].forward(&inp)?;
                prev = Some(out.clone());
                out
            };
            if i > 0 {
                prev = Some(out.clone());
            }
            outputs.push(out);
        }
        Tensor::cat(&outputs, 1)
    }
}

/// Squeeze-Excitation block (uses plain Conv1d since kernel=1).
struct SeBlock {
    conv1: Conv1d,
    conv2: Conv1d,
}

impl SeBlock {
    fn new(in_c: usize, se_c: usize, out_c: usize, vb: &VarBuilder) -> Result<Self> {
        let cfg = Conv1dConfig::default();
        Ok(Self {
            conv1: candle_nn::conv1d(in_c, se_c, 1, cfg, vb.pp("conv1"))?,
            conv2: candle_nn::conv1d(se_c, out_c, 1, cfg, vb.pp("conv2"))?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let mean = x.mean(2)?.unsqueeze(2)?;
        let h = self.conv1.forward(&mean)?.relu()?;
        let scale = candle_nn::ops::sigmoid(&self.conv2.forward(&h)?)?;
        x.broadcast_mul(&scale)
    }
}

/// SqueezeExcitationRes2NetBlock: TDNN1 → Res2Net → TDNN2 → SE + residual.
struct SeRes2NetBlock {
    tdnn1: TdnnBlock,
    res2net: Res2NetBlock,
    tdnn2: TdnnBlock,
    se: SeBlock,
}

impl SeRes2NetBlock {
    fn new(
        in_c: usize,
        out_c: usize,
        scale: usize,
        se_c: usize,
        kernel: usize,
        dilation: usize,
        vb: &VarBuilder,
    ) -> Result<Self> {
        Ok(Self {
            tdnn1: TdnnBlock::new(in_c, out_c, 1, 1, &vb.pp("tdnn1"))?,
            res2net: Res2NetBlock::new(
                out_c,
                out_c,
                scale,
                kernel,
                dilation,
                &vb.pp("res2net_block"),
            )?,
            tdnn2: TdnnBlock::new(out_c, out_c, 1, 1, &vb.pp("tdnn2"))?,
            se: SeBlock::new(out_c, se_c, out_c, &vb.pp("se_block"))?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let h = self.tdnn1.forward(x)?;
        let h = self.res2net.forward(&h)?;
        let h = self.tdnn2.forward(&h)?;
        let h = self.se.forward(&h)?;
        h + x
    }
}

/// Attentive Statistics Pooling.
struct AttentiveStatisticsPooling {
    tdnn: TdnnBlock,
    conv: Conv1d,
}

impl AttentiveStatisticsPooling {
    fn new(channels: usize, attn_channels: usize, vb: &VarBuilder) -> Result<Self> {
        Ok(Self {
            tdnn: TdnnBlock::new(channels * 3, attn_channels, 1, 1, &vb.pp("tdnn"))?,
            conv: candle_nn::conv1d(
                attn_channels,
                channels,
                1,
                Conv1dConfig::default(),
                vb.pp("conv"),
            )?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let (b, c, t) = x.dims3()?;
        // Global statistics
        let mean = x.mean(2)?.unsqueeze(2)?; // [B, C, 1]
        let diff = x.broadcast_sub(&mean)?;
        let var = diff.sqr()?.mean(2)?.unsqueeze(2)?; // [B, C, 1]
        let std = (var + 1e-5)?.sqrt()?;

        let mean_exp = mean.broadcast_as((b, c, t))?;
        let std_exp = std.broadcast_as((b, c, t))?;

        // [x, mean, std] → [B, 3C, T]
        let attn_in = Tensor::cat(&[x, &mean_exp, &std_exp], 1)?;

        // Attention: TDNN(3C→attn_ch, +ReLU) → Tanh → Conv(attn_ch→C) → Softmax
        let attn = self.tdnn.forward(&attn_in)?;
        let attn = attn.tanh()?;
        let attn = self.conv.forward(&attn)?;
        let attn = candle_nn::ops::softmax_last_dim(&attn)?; // softmax over T

        // Weighted mean
        let w_mean = x.broadcast_mul(&attn)?.sum(2)?.unsqueeze(2)?; // [B, C, 1]
        // Weighted std
        let w_diff = x.broadcast_sub(&w_mean)?;
        let w_var = w_diff.sqr()?.broadcast_mul(&attn)?.sum(2)?.unsqueeze(2)?;
        let w_std = (w_var + 1e-5)?.sqrt()?;

        // Output: [B, 2C, 1]
        Tensor::cat(&[&w_mean, &w_std], 1)
    }
}

/// ECAPA-TDNN speaker encoder.
pub struct SpeakerEncoder {
    blocks: Vec<EcapaBlock>,
    mfa: TdnnBlock,
    asp: AttentiveStatisticsPooling,
    fc: Conv1d,
}

enum EcapaBlock {
    Tdnn(TdnnBlock),
    SeRes2Net(Box<SeRes2NetBlock>),
}

impl EcapaBlock {
    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        match self {
            Self::Tdnn(b) => b.forward(x),
            Self::SeRes2Net(b) => b.forward(x),
        }
    }
}

impl SpeakerEncoder {
    /// # Errors
    ///
    /// Returns an error if required weight tensors are missing or have
    /// mismatched shapes in `vb`.
    pub fn new(cfg: &SpeakerEncoderConfig, vb: &VarBuilder) -> Result<Self> {
        let n = cfg.enc_channels.len();
        let mut blocks: Vec<EcapaBlock> = Vec::with_capacity(n - 1);

        // Block 0: initial TDNN
        blocks.push(EcapaBlock::Tdnn(TdnnBlock::new(
            cfg.mel_dim,
            cfg.enc_channels[0],
            cfg.enc_kernel_sizes[0],
            cfg.enc_dilations[0],
            &vb.pp("blocks").pp(0),
        )?));

        // Blocks 1..n-2: SE-Res2Net
        for i in 1..(n - 1) {
            let block = SeRes2NetBlock::new(
                cfg.enc_channels[i - 1],
                cfg.enc_channels[i],
                cfg.enc_res2net_scale,
                cfg.enc_se_channels,
                cfg.enc_kernel_sizes[i],
                cfg.enc_dilations[i],
                &vb.pp("blocks").pp(i),
            )?;
            blocks.push(EcapaBlock::SeRes2Net(Box::new(block)));
        }

        // MFA: uses last enc_channels entry
        let mfa_in = cfg.enc_channels[1..(n - 1)].iter().sum::<usize>();
        let mfa = TdnnBlock::new(
            mfa_in,
            cfg.enc_channels[n - 1],
            cfg.enc_kernel_sizes[n - 1],
            cfg.enc_dilations[n - 1],
            &vb.pp("mfa"),
        )?;

        let asp = AttentiveStatisticsPooling::new(
            cfg.enc_channels[n - 1],
            cfg.enc_attention_channels,
            &vb.pp("asp"),
        )?;
        let fc = candle_nn::conv1d(
            cfg.enc_channels[n - 1] * 2,
            cfg.enc_dim,
            1,
            Conv1dConfig::default(),
            vb.pp("fc"),
        )?;

        Ok(Self {
            blocks,
            mfa,
            asp,
            fc,
        })
    }

    /// Forward: input mel `[B, n_mels, T]` → speaker embedding `[B, enc_dim]`.
    pub fn forward(&self, mel: &Tensor) -> Result<Tensor> {
        // blocks[0]: initial TDNN
        let mut x = self.blocks[0].forward(mel)?;

        // blocks[1..]: SE-Res2Net, collect outputs for MFA
        let mut se_outputs = Vec::with_capacity(self.blocks.len() - 1);
        for block in &self.blocks[1..] {
            x = block.forward(&x)?;
            se_outputs.push(x.clone());
        }

        // MFA: concatenate SE-Res2Net outputs along channel dim
        let mfa_in = Tensor::cat(&se_outputs, 1)?;
        let h = self.mfa.forward(&mfa_in)?;

        // ASP: attentive statistics pooling → [B, 2C, 1]
        let pooled = self.asp.forward(&h)?;

        // FC: project to embedding dimension → [B, enc_dim, 1]
        let embed = self.fc.forward(&pooled)?;
        embed.squeeze(2) // [B, enc_dim]
    }
}
