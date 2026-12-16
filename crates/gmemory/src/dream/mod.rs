//! Dormant persistence and execution for memory dream runs.

mod store;

pub use store::{ActiveRun, Admission, DreamRun, DreamStore, DreamStoreError};
