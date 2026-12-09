//! Read-side contracts for the daemon's Tasks family.

pub mod closure;
pub mod commits;
pub mod detail;
pub mod diff;
pub mod family;
pub mod files;
pub mod git;
pub mod graph;
mod http;
pub mod hub;
pub mod mcp;
pub mod model;
mod ordering;
mod policy;
pub mod query;
pub mod refs;
pub mod search;
pub mod suggest;
pub mod write;

pub use graph::{DependencyDirection, dependency_cycles, dependency_tree};
pub use hub::list_cross_project_tasks;
pub use model::task_projections;
pub use query::{TaskQueue, list_task_ids, queue_task_ids};
pub use search::search_tasks;
