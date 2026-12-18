mod float_cast;
mod repeat_kv;

pub(crate) mod layers;
pub(crate) mod qwen3_tts;

#[derive(Clone)]
pub(crate) struct SpeechOptions {
    pub max_new_tokens: usize,
    pub temperature: f64,
    pub top_p: Option<f64>,
    pub repetition_penalty: f32,
}
