//! Memory MCP metadata, independent of runtime binding.

pub(crate) mod backup_tools;
pub mod descriptors;
pub(crate) mod dream_tools;
pub(crate) mod get;
pub(crate) mod id_resolution;
pub mod mem2_tools;
pub(crate) mod read_requests;
pub(crate) mod reads;
pub(crate) mod review_closure;
pub mod review_context;
pub mod review_files;
mod review_lesson;
pub mod review_record;
pub mod review_retire;
pub mod review_tools;
pub(crate) mod scope;
pub(crate) mod surface;
mod write_requests;
pub(crate) mod write_tools;
