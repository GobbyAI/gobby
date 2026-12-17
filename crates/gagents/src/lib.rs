//! The agents crate: the checkouts route family for `/api/source-control/worktrees` and
//! `/api/source-control/clones`, the one HTTP admission class its rows and the agents rows
//! declare, and the machine effects seam gdaemon implements. The agents family and the
//! agent run domain are declared dormant. Definition activation and persona changes are
//! computed by dormant pure functions, with a dormant transaction seam for activation.

pub mod activation;
pub mod activation_reads;
pub mod admission;
pub mod apply_definition;
pub mod apply_persona;
pub mod attention;
pub mod attention_family;
pub mod blocked_run;
pub mod capture;
mod checkout_attribution;
mod checkout_cleanup;
mod checkout_gate;
mod checkout_queries;
pub mod checkout_reads;
mod checkout_status;
mod checkout_sync;
pub mod checkout_tools;
pub mod completion_wait;
pub mod definition_changes;
pub mod definitions;
mod deletion;
pub mod effects;
pub mod family;
pub mod host;
pub mod idle_activity;
pub mod init_timeout;
pub mod mcp;
pub mod messaging;
pub mod parked;
pub mod personas;
pub mod recovery;
pub mod release;
pub mod remote_report_sandbox;
pub mod remote_report_workspace;
pub mod retry;
pub mod run_list_route;
mod run_liveness;
pub mod run_outcome;
pub mod run_reads;
mod run_sandbox_record;
pub use run_sandbox_record::retained_violation_count;
pub mod run_store;
pub mod running_route;
pub mod runs;
pub mod session_port;
pub mod session_start_activation;
pub mod sessions_read;
pub mod spawn_capability_facts;
pub mod spawn_capability_recollect;
pub mod spawn_eligibility;
pub mod spawn_evaluation;
pub mod spawn_fact_sources;
pub mod spawn_initial_variables;
pub mod spawn_launch_model;
pub mod spawn_model_compatibility;
pub mod spawn_occupancy;
pub mod spawn_prepare;
pub mod spawn_provider;
pub mod spawn_reasoning;
pub mod spawn_resume_metadata;
pub mod spawn_write_grants;
pub mod spawned_clear;
pub mod stale;
pub mod step_instances;
pub mod step_recovery;
pub mod structured_end;
pub mod stuck;
pub mod terminal_turn_observer;
pub mod termination;
pub mod turn;
pub mod workspaces;

pub use family::{AGENTS, AgentsFamily, CHECKOUTS, CheckoutsFamily};
