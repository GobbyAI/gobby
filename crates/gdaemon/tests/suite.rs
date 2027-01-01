//! Integration suite for `gobby-daemon`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

#![recursion_limit = "256"]

// Shared helpers load once here; every test module reaches them through `super`.
#[path = "common/mod.rs"]
mod common;

#[cfg(unix)]
mod acknowledged_stale_sweep;
#[cfg(unix)]
mod admin_lifecycle;
#[cfg(unix)]
#[path = "agent_workspace_maintenance.rs"]
mod agent_workspace_maintenance;
mod agent_workspaces;
mod agent_workspaces_routed;
mod chat_launch;
mod dispatch_mutex_refresh;
mod fixture_database;
mod hook_session_end_termination;

#[path = "node_support/mod.rs"]
mod node_support;

#[path = "a1_native_replay.rs"]
#[cfg(unix)]
mod a1_native_replay;

#[path = "admission_agent.rs"]
#[cfg(unix)]
mod admission_agent;

#[path = "admission_cookie.rs"]
mod admission_cookie;

#[path = "admission_cors.rs"]
mod admission_cors;

#[path = "admission_grant.rs"]
#[cfg(unix)]
mod admission_grant;

#[path = "admission_internal.rs"]
mod admission_internal;

#[path = "admission_isolation.rs"]
mod admission_isolation;

#[path = "admission_local.rs"]
#[cfg(unix)]
mod admission_local;

#[path = "admission_renewal.rs"]
#[cfg(unix)]
mod admission_renewal;

#[path = "admission_runtime_public.rs"]
#[cfg(unix)]
mod admission_runtime_public;

#[path = "admission_signed.rs"]
#[cfg(unix)]
mod admission_signed;

#[path = "admission_wiring.rs"]
mod admission_wiring;

#[cfg(unix)]
mod ag4_checkouts_admission;

mod ag4_checkouts_cleanup;
mod ag4_checkouts_delete;
#[path = "ag4_checkouts_fence.rs"]
mod ag4_checkouts_fence;

#[path = "ag4_cargo_target_link.rs"]
#[cfg(unix)]
mod ag4_cargo_target_link;
#[path = "ag4_checkouts_attribution.rs"]
mod ag4_checkouts_attribution;
#[path = "ag4_checkouts_create.rs"]
mod ag4_checkouts_create;
#[path = "ag4_checkouts_mcp_callers.rs"]
mod ag4_checkouts_mcp_callers;
#[path = "ag4_checkouts_merge.rs"]
mod ag4_checkouts_merge;
#[path = "ag4_checkouts_read.rs"]
mod ag4_checkouts_read;
#[path = "ag4_checkouts_remote_merge.rs"]
mod ag4_checkouts_remote_merge;
#[path = "ag4_checkouts_status.rs"]
mod ag4_checkouts_status;
#[path = "ag4_checkouts_sync.rs"]
mod ag4_checkouts_sync;

#[path = "ai_decisions.rs"]
mod ai_decisions;
#[path = "ai_family_shells.rs"]
mod ai_family_shells;

#[cfg(unix)]
mod attachment_config;

#[cfg(unix)]
#[path = "attachment_owner_relay.rs"]
mod attachment_owner_relay;

#[path = "auth_family.rs"]
mod auth_family;

#[path = "bootstrap_mode.rs"]
mod bootstrap_mode;

#[path = "callers_replay.rs"]
mod callers_replay;

#[path = "chat_history.rs"]
mod chat_history;

#[cfg(unix)]
#[path = "chat_host_claude.rs"]
mod chat_host_claude;

#[cfg(unix)]
#[path = "child_watchdog.rs"]
mod child_watchdog;

#[path = "cli_contract.rs"]
mod cli_contract;

#[cfg(unix)]
mod comms_activation_attachments;
#[cfg(unix)]
mod comms_activation_email;
#[cfg(unix)]
mod comms_activation_lifecycle;
mod comms_activation_logging;
mod comms_activation_operator;
#[cfg(unix)]
mod comms_activation_outbound;
#[cfg(unix)]
mod comms_activation_providers;
#[cfg(unix)]
mod comms_activation_telegram;
#[cfg(unix)]
mod comms_send_ops;

#[path = "compare.rs"]
mod compare;

#[path = "cron_browser.rs"]
mod cron_browser;

#[allow(dead_code)]
#[path = "../../gcron/tests/support/mod.rs"]
mod cron_fixture;

#[cfg(unix)]
#[path = "cron_front_door.rs"]
mod cron_front_door;

#[path = "cron_protection.rs"]
mod cron_protection;

#[path = "cron_runtime.rs"]
mod cron_runtime;

#[path = "cron_system_jobs.rs"]
mod cron_system_jobs;

#[path = "cwd_marker_checkouts.rs"]
mod cwd_marker_checkouts;

#[path = "decoded_path.rs"]
mod decoded_path;

#[path = "family_lifecycle.rs"]
mod family_lifecycle;

#[path = "family_seam.rs"]
mod family_seam;

#[path = "family_template.rs"]
mod family_template;

#[path = "front_door.rs"]
mod front_door;

#[path = "full_daemon.rs"]
mod full_daemon;

#[cfg(unix)]
#[path = "full_daemon_hook_claims.rs"]
mod full_daemon_hook_claims;

#[path = "full_daemon_session_token.rs"]
mod full_daemon_session_token;

#[path = "heartbeat.rs"]
mod heartbeat;

#[path = "hook_agent_instructions.rs"]
mod hook_agent_instructions;

#[path = "hook_agent_prompts.rs"]
mod hook_agent_prompts;

#[path = "hook_deferred_activation.rs"]
mod hook_deferred_activation;

#[path = "hook_execution.rs"]
mod hook_execution;

#[path = "hook_inbox_drain.rs"]
mod hook_inbox_drain;

#[path = "hook_receipt_retention.rs"]
mod hook_receipt_retention;

#[path = "hook_skill_metadata.rs"]
mod hook_skill_metadata;

#[path = "hooks_activation_reconcile.rs"]
mod hooks_activation_reconcile;

#[path = "hooks_agent_run_recovery.rs"]
mod hooks_agent_run_recovery;

#[path = "hooks_ingress.rs"]
mod hooks_ingress;

#[path = "hooks_node.rs"]
mod hooks_node;

#[path = "hooks_node_door.rs"]
mod hooks_node_door;

#[path = "hooks_policy.rs"]
mod hooks_policy;

#[path = "hooks_receipts.rs"]
mod hooks_receipts;

#[path = "hooks_replay.rs"]
mod hooks_replay;

#[path = "hooks_thread_credential.rs"]
mod hooks_thread_credential;

#[path = "hooks_webhooks.rs"]
mod hooks_webhooks;

#[path = "hook_webhook_adapter.rs"]
mod hook_webhook_adapter;

#[path = "http_contracts.rs"]
mod http_contracts;

#[cfg(unix)]
mod sandbox_reaper;

#[cfg(unix)]
mod secret_forward;

#[cfg(unix)]
mod session_terminal_expiry;

#[cfg(unix)]
mod session_terminals;

#[cfg(unix)]
mod transcript_mirror_ops;

#[path = "sessions_artifact_dispatch.rs"]
mod sessions_artifact_dispatch;

#[path = "sessions_jobs.rs"]
mod sessions_jobs;

#[path = "sessions_message_dispatch.rs"]
mod sessions_message_dispatch;

mod sessions_isolated_workspace;
#[path = "sessions_lookup.rs"]
mod sessions_lookup;
mod sessions_read_services;
mod sessions_readonly;
mod sessions_reads;

#[path = "sessions_ports.rs"]
mod sessions_ports;

#[path = "sessions_transcripts.rs"]
mod sessions_transcripts;
mod sessions_windows;

#[path = "http_replay/mod.rs"]
mod http_replay;

#[path = "lease.rs"]
mod lease;

#[path = "lifecycle.rs"]
mod lifecycle;

#[path = "logging.rs"]
mod logging;

#[path = "loopback_network.rs"]
mod loopback_network;

#[path = "mcp_caller_equivalence.rs"]
mod mcp_caller_equivalence;

#[path = "mcp_caller_sessions.rs"]
mod mcp_caller_sessions;

#[path = "mcp_cancel.rs"]
mod mcp_cancel;

// The pool tests drive the `gdaemon-mcp-fixture` binary, which only this feature builds.
#[cfg(all(unix, feature = "mcp-fixture"))]
#[path = "mcp_client.rs"]
mod mcp_client;

#[cfg(all(unix, feature = "mcp-fixture"))]
#[path = "mcp_client_http.rs"]
mod mcp_client_http;

#[cfg(all(unix, feature = "mcp-fixture"))]
#[path = "mcp_client_stdio.rs"]
mod mcp_client_stdio;

#[path = "mcp_compat_client.rs"]
mod mcp_compat_client;

#[cfg(unix)]
#[path = "mcp_compare_tools.rs"]
mod mcp_compare_tools;

#[path = "mcp_completion.rs"]
mod mcp_completion;

#[path = "mcp_confined_lists.rs"]
#[cfg(unix)]
mod mcp_confined_lists;

#[cfg(unix)]
mod mcp_coordination_wait;

#[path = "mcp_discovery.rs"]
#[cfg(unix)]
mod mcp_discovery;

#[path = "mcp_gateway.rs"]
mod mcp_gateway;
mod mem2_dispatch_gateway;
mod memory_cutover;
mod memory_dream;
#[cfg(unix)]
mod memory_native;

#[cfg(unix)]
mod config_patch_authorization;

#[path = "mcp_guards.rs"]
mod mcp_guards;

#[path = "mcp_gw2_agent.rs"]
mod mcp_gw2_agent;

#[path = "mcp_gw2_harness.rs"]
mod mcp_gw2_harness;

#[path = "mcp_gw2_native.rs"]
mod mcp_gw2_native;

#[path = "mcp_gw2_replay.rs"]
mod mcp_gw2_replay;

#[path = "mcp_gw2_stdio.rs"]
mod mcp_gw2_stdio;

#[path = "mcp_hosts.rs"]
mod mcp_hosts;

#[path = "mcp_intercept.rs"]
#[cfg(unix)]
mod mcp_intercept;

#[path = "mcp_mount.rs"]
#[cfg(unix)]
mod mcp_mount;

#[cfg(unix)]
#[path = "mcp_policy_bind.rs"]
mod mcp_policy_bind;

mod mcp_bridge_routes;

#[path = "mcp_preflight.rs"]
mod mcp_preflight;

#[cfg(unix)]
#[path = "mcp_pipeline_tools.rs"]
mod mcp_pipeline_tools;

#[cfg(unix)]
#[path = "mcp_proxy_compat.rs"]
mod mcp_proxy_compat;

#[path = "mcp_registry_hook.rs"]
mod mcp_registry_hook;
#[path = "mcp_registry_management.rs"]
mod mcp_registry_management;

mod mcp_spawn_capabilities;
#[cfg(unix)]
#[path = "mcp_spawn_own_token.rs"]
mod mcp_spawn_own_token;
mod mcp_spawn_preview;
#[path = "mcp_tool_results.rs"]
mod mcp_tool_results;

#[path = "mcp_resolve.rs"]
mod mcp_resolve;

#[cfg(unix)]
#[path = "native_daemon_notices.rs"]
mod native_daemon_notices;

#[cfg(unix)]
#[path = "mcp_rest.rs"]
mod mcp_rest;

#[cfg(unix)]
#[path = "mcp_rest_cancel.rs"]
mod mcp_rest_cancel;

#[path = "mcp_routing.rs"]
mod mcp_routing;

#[path = "mcp_runtime.rs"]
mod mcp_runtime;

#[path = "mcp_session.rs"]
#[cfg(unix)]
mod mcp_session;

#[cfg(unix)]
#[path = "mcp_session_argument.rs"]
mod mcp_session_argument;

#[path = "native_ws_transport.rs"]
mod native_ws_transport;

#[path = "node_agents.rs"]
mod node_agents;

#[cfg(windows)]
#[path = "node_support/launch_tests.rs"]
mod windows_node_launch;

#[path = "node_checkouts.rs"]
mod node_checkouts;

#[path = "node_code_index_warning.rs"]
mod node_code_index_warning;

#[path = "node_command_corpus.rs"]
mod node_command_corpus;

#[path = "node_command_parity.rs"]
mod node_command_parity;

#[path = "node_detection_manifests.rs"]
mod node_detection_manifests;

#[path = "node_hooks.rs"]
mod node_hooks;

#[path = "node_hub_ingress.rs"]
mod node_hub_ingress;

#[path = "node_internal_route.rs"]
mod node_internal_route;

#[path = "node_prompt_delivery_failure.rs"]
mod node_prompt_delivery_failure;

#[path = "node_remote_reconcile.rs"]
mod node_remote_reconcile;

#[path = "node_remote_reconcile_effects.rs"]
mod node_remote_reconcile_effects;

#[path = "node_report_inbox.rs"]
mod node_report_inbox;
#[path = "node_reported_panes.rs"]
mod node_reported_panes;

#[path = "node_terminate_run.rs"]
mod node_terminate_run;

#[path = "node_terminate_verdict.rs"]
mod node_terminate_verdict;

#[path = "node_workspace_bind.rs"]
mod node_workspace_bind;

#[cfg(unix)]
#[path = "node_stale_workspace_resume.rs"]
mod node_stale_workspace_resume;

#[path = "nodes.rs"]
mod nodes;

#[path = "obs_family.rs"]
mod obs_family;

#[path = "obs_observations.rs"]
mod obs_observations;

#[path = "obs_feedback.rs"]
mod obs_feedback;
#[path = "obs_feedback_routes.rs"]
mod obs_feedback_routes;
#[path = "obs_feedback_tools.rs"]
mod obs_feedback_tools;

#[path = "obs_periodic.rs"]
mod obs_periodic;

#[path = "obs_status.rs"]
mod obs_status;

#[path = "oneshot_admission.rs"]
mod oneshot_admission;

#[cfg(unix)]
mod oneshot_build_sweep;

#[path = "oneshot_content_sync.rs"]
mod oneshot_content_sync;

#[path = "oneshot_contract.rs"]
mod oneshot_contract;

#[path = "oneshot_datastores.rs"]
mod oneshot_datastores;

#[path = "oneshot_memory_restore.rs"]
mod oneshot_memory_restore;

#[path = "oneshot_handoff_guard.rs"]
mod oneshot_handoff_guard;

#[path = "oneshot_hub_backup.rs"]
mod oneshot_hub_backup;

#[path = "oneshot_auth_credentials.rs"]
mod oneshot_auth_credentials;

#[path = "oneshot_files_migrate.rs"]
mod oneshot_files_migrate;

#[path = "oneshot_pack.rs"]
mod oneshot_pack;

#[path = "oneshot_postgres_admin.rs"]
mod oneshot_postgres_admin;

#[path = "oneshot_postgres_backup.rs"]
mod oneshot_postgres_backup;

#[path = "oneshot_project_init.rs"]
mod oneshot_project_init;

#[path = "oneshot_provider_hook_settings.rs"]
mod oneshot_provider_hook_settings;

#[cfg(unix)]
mod oneshot_srt_install;

#[path = "oneshot_start_proof.rs"]
mod oneshot_start_proof;

#[path = "oneshot_status_read.rs"]
mod oneshot_status_read;

mod oneshot_secrets;
#[path = "oneshot_token_ledger.rs"]
mod oneshot_token_ledger;

#[path = "oneshot_ui.rs"]
mod oneshot_ui;

#[path = "pane_detection_corpus.rs"]
mod pane_detection_corpus;

#[path = "pane_detection_warnings.rs"]
mod pane_detection_warnings;

#[cfg(unix)]
#[path = "panic_line.rs"]
mod panic_line;

#[path = "pid_file_golden.rs"]
mod pid_file_golden;

#[path = "pipeline_completions.rs"]
mod pipeline_completions;

#[path = "pipeline_tool_host.rs"]
mod pipeline_tool_host;

#[path = "pipeline_wait_host.rs"]
mod pipeline_wait_host;

#[path = "pool_budget.rs"]
mod pool_budget;

#[path = "project_admission.rs"]
mod project_admission;

#[cfg(unix)]
#[path = "project_purge_serve.rs"]
mod project_purge_serve;

#[path = "projects_browser_admission.rs"]
mod projects_browser_admission;

#[cfg(unix)]
mod plans_registry_mcp;
#[cfg(unix)]
#[path = "projects_mcp.rs"]
mod projects_mcp;

#[cfg(unix)]
#[path = "projects_routing.rs"]
mod projects_routing;

#[path = "recovery_crash_points.rs"]
mod recovery_crash_points;

#[path = "recovery_order.rs"]
mod recovery_order;

#[path = "recovery_serve.rs"]
mod recovery_serve;

mod rule2_evaluate_agent;
mod rule2_rules;
mod rule2_session_variables;

#[path = "rule2/support.rs"]
mod rule2_support;

mod rule2_variables;

#[path = "release_workflow.rs"]
mod release_workflow;

mod route_fallback;

#[path = "run_modes.rs"]
mod run_modes;

#[path = "schema_cli.rs"]
mod schema_cli;

#[path = "service_drain/mod.rs"]
#[cfg(unix)]
mod service_drain;

#[path = "service_lifecycle/mod.rs"]
mod service_lifecycle;

mod skills_family;
mod skills_http;
#[cfg(unix)]
mod skills_node;
mod skills_node_transport;

#[path = "src_admission.rs"]
mod src_admission;

#[path = "startup_hub.rs"]
mod startup_hub;

#[path = "startup_identity.rs"]
mod startup_identity;

#[path = "startup_no_worker.rs"]
#[cfg(unix)]
mod startup_no_worker;

#[cfg(windows)]
mod windows_native_start;

#[path = "startup_progress_row.rs"]
#[cfg(unix)]
mod startup_progress_row;

#[path = "startup_readiness_config.rs"]
mod startup_readiness_config;

#[path = "startup_sequence.rs"]
#[cfg(unix)]
mod startup_sequence;

#[path = "tasks_read.rs"]
mod tasks_read;

#[path = "tasks_operator.rs"]
mod tasks_operator;

#[cfg(unix)]
mod task_candidates;
#[cfg(unix)]
mod task_checkout_probe;
mod task_session_activity;
mod task_write_replay;
#[path = "tasks_write.rs"]
mod tasks_write;

mod terminal_family_inventory;
#[cfg(unix)]
mod terminal_family_tools;
mod terminal_family_writes;
mod terminal_family_ws;

#[path = "tpl_agent_http.rs"]
mod tpl_agent_http;

#[path = "tpl_agent_mcp.rs"]
mod tpl_agent_mcp;

#[path = "tpl_retention.rs"]
mod tpl_retention;

#[path = "tpl_startup.rs"]
mod tpl_startup;

#[path = "ui_dispatch.rs"]
mod ui_dispatch;

#[path = "ui_lifecycle.rs"]
#[cfg(unix)]
mod ui_lifecycle;

mod voice_cutover;
mod voice_registration;
mod voice_speech;

#[cfg(unix)]
mod voice_vocab;

#[path = "web_chat_health.rs"]
mod web_chat_health;

#[cfg(unix)]
mod webui_replay;

#[path = "waivers.rs"]
mod waivers;

mod workspace_family;

mod workflow_reload_adapters;

#[path = "ws_broker.rs"]
mod ws_broker;

#[path = "seam_ws.rs"]
mod seam_ws;

#[path = "ws_envelope_golden.rs"]
mod ws_envelope_golden;

#[path = "ws_golden_proxy.rs"]
mod ws_golden_proxy;

#[path = "write_fence_scan.rs"]
mod write_fence_scan;

#[path = "ag4_checkouts_descriptors.rs"]
mod ag4_checkouts_descriptors;
