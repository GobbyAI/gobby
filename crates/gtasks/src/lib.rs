//! Read-side contracts for the daemon's Tasks family.

pub mod admission;
mod attestations;
pub mod close;
pub mod closure;
pub mod commits;
pub mod detail;
pub mod diff;
pub mod expansion;
pub mod family;
pub mod files;
pub mod git;
pub mod graph;
mod http;
pub mod hub;
pub mod landing;
pub mod landing_freeze;
pub mod lifecycle;
pub mod lineage;
pub mod mcp;
pub mod model;
pub mod operator_list;
mod ordering;
mod policy;
pub mod query;
pub mod refs;
pub mod search;
pub mod session_refs;
pub mod suggest;
pub mod targets;
pub mod write;

pub use graph::{DependencyDirection, dependency_cycles, dependency_tree};
pub use http::claim::{AssignmentNotifier, AssignmentNotifierPort, CheckoutProbePort};
pub use hub::list_cross_project_tasks;
pub use model::task_projections;
pub use query::{TaskLineageError, TaskQueue, list_task_ids, queue_task_ids, task_lineage};
pub use search::search_tasks;
