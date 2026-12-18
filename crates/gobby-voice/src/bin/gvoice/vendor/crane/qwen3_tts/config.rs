//! Hugging Face Qwen3-TTS configuration.
use serde::Deserialize;
use std::collections::HashMap;

fn default_rope_theta() -> f64 {
    1_000_000.0
}
fn default_rms_norm_eps() -> f64 {
    1e-6
}
fn default_num_code_groups() -> usize {
    16
}
fn default_head_dim() -> usize {
    128
}
fn default_max_position_embeddings() -> usize {
    32768
}

/// Code predictor config (sub-talker).
#[derive(Debug, Clone, Deserialize)]
pub struct CodePredictorConfig {
    #[serde(default = "default_vocab_size_2048")]
    pub vocab_size: usize,
    pub hidden_size: usize,
    pub intermediate_size: usize,
    pub num_hidden_layers: usize,
    pub num_attention_heads: usize,
    pub num_key_value_heads: usize,
    #[serde(default = "default_head_dim")]
    pub head_dim: usize,
    #[serde(default = "default_rms_norm_eps")]
    pub rms_norm_eps: f64,
    #[serde(default = "default_rope_theta")]
    pub rope_theta: f64,
    #[serde(default)]
    pub attention_bias: bool,
    #[serde(default = "default_num_code_groups")]
    pub num_code_groups: usize,
    #[serde(default = "default_max_position_embeddings")]
    pub max_position_embeddings: usize,
}
fn default_vocab_size_2048() -> usize {
    2048
}

/// Talker config.
#[derive(Debug, Clone, Deserialize)]
pub struct TalkerConfig {
    pub vocab_size: usize,
    pub hidden_size: usize,
    pub intermediate_size: usize,
    pub num_hidden_layers: usize,
    pub num_attention_heads: usize,
    pub num_key_value_heads: usize,
    #[serde(default = "default_head_dim")]
    pub head_dim: usize,
    #[serde(default = "default_rms_norm_eps")]
    pub rms_norm_eps: f64,
    #[serde(default = "default_rope_theta")]
    pub rope_theta: f64,
    #[serde(default)]
    pub attention_bias: bool,
    #[serde(default = "default_text_hidden_size")]
    pub text_hidden_size: usize,
    #[serde(default = "default_text_vocab_size")]
    pub text_vocab_size: usize,
    #[serde(default = "default_max_position_embeddings")]
    pub max_position_embeddings: usize,
    pub code_predictor_config: CodePredictorConfig,

    // Special token IDs
    #[serde(default)]
    pub codec_eos_token_id: usize,
    #[serde(default)]
    pub codec_think_id: usize,
    #[serde(default)]
    pub codec_nothink_id: usize,
    #[serde(default)]
    pub codec_think_bos_id: usize,
    #[serde(default)]
    pub codec_think_eos_id: usize,
    #[serde(default)]
    pub codec_pad_id: usize,
    #[serde(default)]
    pub codec_bos_id: usize,

    /// Language name → codec token id
    #[serde(default)]
    pub codec_language_id: HashMap<String, usize>,
}

fn default_text_hidden_size() -> usize {
    2048
}
fn default_text_vocab_size() -> usize {
    151936
}

/// Speaker encoder config (ECAPA-TDNN).
#[derive(Debug, Clone, Deserialize)]
pub struct SpeakerEncoderConfig {
    #[serde(default = "default_mel_dim")]
    pub mel_dim: usize,
    #[serde(default = "default_enc_dim")]
    pub enc_dim: usize,
    #[serde(default = "default_enc_channels")]
    pub enc_channels: Vec<usize>,
    #[serde(default = "default_enc_kernel_sizes")]
    pub enc_kernel_sizes: Vec<usize>,
    #[serde(default = "default_enc_dilations")]
    pub enc_dilations: Vec<usize>,
    #[serde(default = "default_enc_attention_channels")]
    pub enc_attention_channels: usize,
    #[serde(default = "default_enc_res2net_scale")]
    pub enc_res2net_scale: usize,
    #[serde(default = "default_enc_se_channels")]
    pub enc_se_channels: usize,
}
fn default_mel_dim() -> usize {
    128
}
fn default_enc_dim() -> usize {
    1024
}
fn default_enc_channels() -> Vec<usize> {
    vec![512, 512, 512, 512, 1536]
}
fn default_enc_kernel_sizes() -> Vec<usize> {
    vec![5, 3, 3, 3, 1]
}
fn default_enc_dilations() -> Vec<usize> {
    vec![1, 2, 3, 4, 1]
}
fn default_enc_attention_channels() -> usize {
    128
}
fn default_enc_res2net_scale() -> usize {
    8
}
fn default_enc_se_channels() -> usize {
    128
}

impl Default for SpeakerEncoderConfig {
    fn default() -> Self {
        Self {
            mel_dim: default_mel_dim(),
            enc_dim: default_enc_dim(),
            enc_channels: default_enc_channels(),
            enc_kernel_sizes: default_enc_kernel_sizes(),
            enc_dilations: default_enc_dilations(),
            enc_attention_channels: default_enc_attention_channels(),
            enc_res2net_scale: default_enc_res2net_scale(),
            enc_se_channels: default_enc_se_channels(),
        }
    }
}

/// Top-level Qwen3-TTS config (loaded from `config.json`).
#[derive(Debug, Clone, Deserialize)]
pub struct Qwen3TTSConfig {
    pub talker_config: TalkerConfig,
    #[serde(default)]
    pub speaker_encoder_config: SpeakerEncoderConfig,
    #[serde(default)]
    pub tts_model_type: Option<String>,
    #[serde(default = "default_tts_bos")]
    pub tts_bos_token_id: u32,
    #[serde(default = "default_tts_eos")]
    pub tts_eos_token_id: u32,
    #[serde(default = "default_tts_pad")]
    pub tts_pad_token_id: u32,
}

fn default_tts_bos() -> u32 {
    151672
}
fn default_tts_eos() -> u32 {
    151673
}
fn default_tts_pad() -> u32 {
    151671
}
