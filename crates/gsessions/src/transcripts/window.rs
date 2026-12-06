use std::io;
use std::path::Path;

use serde::Serialize;

use super::parser::CliFormat;
use super::render::RenderedMessage;

#[derive(Clone, Copy, Debug)]
pub enum WindowOrder {
    Head,
    Tail,
}

#[derive(Clone, Copy, Debug)]
pub struct WindowRequest {
    pub limit: usize,
    pub offset: usize,
    pub order: WindowOrder,
    pub max_span: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct WindowResult {
    pub groups: Vec<RenderedMessage>,
    pub returned_count: usize,
    pub total_groups: usize,
    pub parsed_message_count: usize,
    pub degraded: bool,
    pub degraded_reason: Option<String>,
}

pub fn render_window(
    _path: &Path,
    _format: CliFormat,
    _session_id: &str,
    _request: WindowRequest,
) -> io::Result<WindowResult> {
    Err(io::ErrorKind::Unsupported.into())
}
