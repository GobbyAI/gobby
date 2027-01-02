//! Library surface of `gdaemon`, shared by the binary and its integration tests.
#![deny(clippy::print_stderr)]
#![recursion_limit = "256"]

pub mod admin_lifecycle;
pub mod agent_effects;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod agent_mutation_http;
#[cfg(unix)]
pub mod agent_prompt_sweep;
pub mod agent_spawn;
pub(crate) mod agent_spawn_facts;
pub mod agent_spawn_http;
pub mod agent_spawn_preview;
mod agent_tools;
pub use agent_tools::checkpoint::CheckpointWrite;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use agent_tools::unregister::UnregisterServices;
pub mod feedback_tools;
pub mod review_launch;
pub use agent_tools::coordination_wait;
pub use agent_tools::install_assignment_notifier;
mod active_config;
pub mod agent_workspace_maintenance;
pub mod agent_workspaces;
pub mod ai_transport;
#[cfg(test)]
#[path = "ai_transport/tests.rs"]
mod ai_transport_tests;
pub mod auth_family;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod blocked_run_host;
mod casefold;
#[cfg(unix)]
pub mod chat_hosts;
pub mod chat_launch;
pub mod checkout_cargo_link;
pub mod checkout_create_effects;
pub(crate) mod checkout_recovery;
pub mod closure_evaluator;
mod codex_thread_actions;
pub mod codex_thread_credential;
pub mod codex_thread_hosts;
pub mod codex_thread_seat;
pub mod codex_window_code;
pub mod comms_activation;
#[cfg(unix)]
pub mod comms_send_ops;
pub mod completion_delivery;
pub mod cron_runtime;
pub mod cwd_marker_checkouts;
pub mod expansion_compile;
pub mod expansion_runtime;
pub mod family_start;
pub mod front_door;
pub mod heartbeat;
pub mod hold_open_interactions;
pub mod hook_activation_reconcile;
pub mod hook_agent_prompts;
pub mod hook_clear_seat;
pub mod hook_cli_claim_store;
pub mod hook_deferred_activation;
pub mod hook_definition_reads;
pub mod hook_dispatch_composition;
pub mod hook_edit_owners;
pub mod hook_fact_reads;
pub mod hook_flip_lifecycle;
pub mod hook_handlers;
pub mod hook_handoff_delivery;
pub mod hook_inbox_drain;
pub mod hook_mirror_targets;
pub mod hook_pre_compact;
pub mod hook_preparation;
pub mod hook_preparation_composition;
pub mod hook_preparation_reads;
pub mod hook_process_liveness;
pub mod hook_receipt_ack;
mod hook_receipt_settlement;
pub mod hook_response_observers;
pub mod hook_resume_finalize;
pub mod hook_rule_queries;
pub mod hook_seat_owners;
pub mod hook_session_end;
pub mod hook_skill_metadata;
mod hook_spool;
pub mod hook_startup_registration;
pub mod hook_summary;
pub mod hook_webhooks;
pub mod hub_launch;
pub mod lease;
pub mod lifecycle;
pub mod logging;
pub mod mcp;
pub mod mcp_client;
pub mod native_pools;
pub mod native_seat_repair;
pub mod node_commands;
pub mod node_setup;
pub mod nodes;
pub mod oneshot;
pub mod pane_detection;
pub mod panic_line;
pub mod periodic;
pub mod pipeline_host;
#[cfg(unix)]
mod plans_registry;
pub mod provider_project_hooks;
mod retention;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod run_cleanup;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod run_terminal;
pub mod serve;
mod session_liveness;
#[cfg(unix)]
pub mod session_terminals;
pub mod sessions_jobs;
pub mod sessions_ports;
pub mod sessions_windows;
pub mod startup;
#[cfg(any(unix, windows))]
pub mod state;
#[cfg(any(unix, windows))]
mod state_services;
#[cfg(unix)]
pub mod task_candidates;
#[cfg(unix)]
pub mod task_checkout_probe;
pub mod task_session_activity;
mod terminal_actor;
#[cfg(unix)]
mod terminal_tools;
pub mod transcript_mirror_ops;
#[cfg(unix)]
pub mod tree_adoption;
pub mod ui_serving;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod unhealthy_ports;
pub mod voice_audio;
pub mod voice_speech;
pub mod voice_ws_host;
pub mod wake_host;
pub mod web_chat_health;
pub mod websocket;
mod workspace_effects;
