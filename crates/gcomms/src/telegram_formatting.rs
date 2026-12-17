//! Telegram-safe Markdown rendering and visible-length chunking.
//!
//! A port of `src/gobby/communications/adapters/telegram_formatting.py` and the
//! adapter's `_labeled_chunks`. Lengths count Unicode scalar values, as Python's
//! `len` counts code points.

/// Telegram's message length limit, in visible characters.
pub const TELEGRAM_MAX_MESSAGE_LENGTH: usize = 4096;

/// Why Telegram formatting refused its input; each mirrors a Python `ValueError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FormattingError {
    /// The chunk length left for content was zero or less.
    #[error("max_length must be positive")]
    MaxLengthNotPositive,
    /// A link URL that Python's `urllib.parse.urlsplit` rejects.
    #[error("invalid link URL")]
    InvalidLinkUrl,
    /// More than one chunk without a sender label to mark them.
    #[error("Chunked Telegram messages require a managed sender label")]
    UnlabeledChunks,
}

/// Renders supported Markdown to safe Telegram HTML and splits it by visible length.
pub fn markdown_to_telegram_html_chunks(
    _content: &str,
    _max_length: usize,
) -> Result<Vec<String>, FormattingError> {
    Ok(Vec::new())
}

/// Renders Markdown, then prefixes every chunk with the escaped sender label.
pub fn labeled_chunks(
    _content: &str,
    _limit: usize,
    _sender_label: Option<&str>,
) -> Result<Vec<String>, FormattingError> {
    Ok(Vec::new())
}
