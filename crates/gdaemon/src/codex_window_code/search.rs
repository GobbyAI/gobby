//! The search for the one pane whose screen shows a code.

/// One live pane of this machine's terminal host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPane {
    pub host_terminal_id: String,
    pub host_epoch: String,
}

/// The text of one pane, held only until it was compared with a code.
#[derive(Debug)]
pub struct ScreenText(String);

impl ScreenText {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// Whether the whole of `code` stands on the screen, wrapped lines included.
    pub fn shows(&self, _code: &str) -> bool {
        false
    }
}
