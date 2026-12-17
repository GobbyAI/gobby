//! The terminal a comms verb that writes prompts on, read the way Click reads it.

/// Where prompts read their answers, and the text shown before each prompt.
pub struct Console {
    shown: String,
}

impl Console {
    /// Answers read from `input`, as if piped: never a terminal.
    #[must_use]
    pub fn scripted(_input: &str) -> Self {
        Self {
            shown: String::new(),
        }
    }

    /// The text shown so far: everything printed before or by a prompt.
    #[must_use]
    pub fn shown(&self) -> &str {
        &self.shown
    }
}
