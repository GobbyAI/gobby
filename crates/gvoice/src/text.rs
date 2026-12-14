//! Text preparation for speech synthesis.

/// Prepare text for speech synthesis.
pub fn normalize_tts_text(text: &str) -> String {
    text.to_owned()
}

/// Collect text fragments into chunks for speech synthesis.
pub struct SentenceBuffer {
    _private: (),
}

impl SentenceBuffer {
    /// Create an empty buffer with minimum sentence and maximum chunk lengths.
    pub fn new(_min_length: usize, _max_chunk_chars: usize) -> Self {
        Self { _private: () }
    }

    /// Accept a text fragment and return the chunks ready for synthesis.
    pub fn feed(&mut self, _fragment: &str) -> Vec<String> {
        Vec::new()
    }

    /// Return the remaining chunks and clear the buffer.
    pub fn flush(&mut self) -> Vec<String> {
        Vec::new()
    }
}
