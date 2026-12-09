//! Requests for the plain memory read service.

#[derive(Clone, Copy)]
pub(crate) enum ReadTool {
    List,
    Search,
    Stats,
}
