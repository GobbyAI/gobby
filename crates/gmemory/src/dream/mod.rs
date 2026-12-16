//! Dormant persistence and execution for memory dream runs.

mod options;
mod store;

pub use store::{ActiveRun, Admission, DreamRun, DreamStore, DreamStoreError};
