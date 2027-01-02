//! Integration suite for `gobby-client`.
//!
//! Each top-level test file is one module of this program, so the crate builds a
//! single integration test binary. A module that needs a feature carries its `cfg`
//! here, where its former `required-features` gated a separate binary.

// Shared helpers load once here; every test module reaches them through `super`.
#[path = "mock_daemon/mod.rs"]
mod mock_daemon;

#[path = "mock_daemon/draw.rs"]
mod draw;

#[path = "arrange.rs"]
mod arrange;

#[path = "arrange_refs.rs"]
mod arrange_refs;

#[path = "attention_flow.rs"]
mod attention_flow;

#[path = "client_loop.rs"]
mod client_loop;

#[path = "command_mode.rs"]
mod command_mode;

#[path = "node_pane_refusal.rs"]
mod node_pane_refusal;

#[path = "nodes_verbs.rs"]
mod nodes_verbs;

#[path = "config_verb.rs"]
mod config_verb;

#[path = "embeddings_verbs.rs"]
mod embeddings_verbs;

#[path = "hooks_run_operator.rs"]
mod hooks_run_operator;

#[path = "webhook_verbs.rs"]
mod webhook_verbs;

#[path = "pipeline_operator_verbs.rs"]
mod pipeline_operator_verbs;
#[path = "rules_file_verbs.rs"]
mod rules_file_verbs;

#[path = "feedback_verbs.rs"]
mod feedback_verbs;

#[path = "panes_verbs.rs"]
mod panes_verbs;

#[path = "skills_verbs.rs"]
mod skills_verbs;

#[path = "memory_dream_verbs.rs"]
mod memory_dream_verbs;

#[path = "memory_record_verbs.rs"]
mod memory_record_verbs;

#[path = "memory_gap_verbs.rs"]
mod memory_gap_verbs;

#[path = "memory_restore_verb.rs"]
mod memory_restore_verb;

#[path = "merge_verbs.rs"]
mod merge_verbs;

#[path = "observations_verbs.rs"]
mod observations_verbs;

#[path = "v1b_auth.rs"]
mod v1b_auth;

mod v1b_secrets;

#[path = "v1b_tokens.rs"]
mod v1b_tokens;

#[path = "v1b_ui.rs"]
mod v1b_ui;

#[path = "v1b_init.rs"]
mod v1b_init;

#[path = "v1b_install.rs"]
mod v1b_install;

mod v1b_install_managed_binaries;

#[cfg(unix)]
#[path = "v1b_install_ocr.rs"]
mod v1b_install_ocr;

#[cfg(unix)]
#[path = "v1b_install_srt.rs"]
mod v1b_install_srt;

#[path = "v1b_sync.rs"]
mod v1b_sync;

#[cfg(unix)]
mod build_sweep_verb;

#[cfg(unix)]
#[path = "v1b_provider_hooks.rs"]
mod v1b_provider_hooks;

#[path = "v1b_ui_verbs.rs"]
mod v1b_ui_verbs;

#[path = "sessions_verbs.rs"]
mod sessions_verbs;

#[path = "cron_confirmation.rs"]
mod cron_confirmation;

#[path = "session_mutation_verbs.rs"]
mod session_mutation_verbs;

#[path = "agents_verbs.rs"]
mod agents_verbs;

#[path = "sessions_dirty_paths.rs"]
mod sessions_dirty_paths;

#[path = "sessions_restore.rs"]
mod sessions_restore;

#[path = "sessions_restore_path.rs"]
mod sessions_restore_path;

#[path = "sessions_summarize.rs"]
mod sessions_summarize;

#[path = "copy_paste.rs"]
mod copy_paste;

#[path = "daemon_live.rs"]
mod daemon_live;

#[path = "frame_delivery.rs"]
mod frame_delivery;

#[path = "frame_source_live.rs"]
mod frame_source_live;

#[path = "held_workspace_ops.rs"]
mod held_workspace_ops;

#[path = "host_upgrade_recovery.rs"]
#[cfg(unix)]
mod host_upgrade_recovery;

#[path = "info_dialogs.rs"]
mod info_dialogs;

#[path = "install_assets.rs"]
mod install_assets;

#[path = "keybind_help.rs"]
mod keybind_help;

#[path = "keymap.rs"]
mod keymap;

#[path = "lease_control.rs"]
mod lease_control;

#[path = "lease_verb.rs"]
mod lease_verb;

#[path = "wakes_verb.rs"]
mod wakes_verb;

#[path = "logging.rs"]
mod logging;

#[path = "loop_liveness.rs"]
mod loop_liveness;

#[path = "marks.rs"]
mod marks;

#[path = "mcp_server.rs"]
mod mcp_server;

#[path = "menu_bar.rs"]
mod menu_bar;

#[path = "operator_dispatch.rs"]
mod operator_dispatch;

#[path = "operator_root_options.rs"]
mod operator_root_options;

#[path = "worktrees_verbs.rs"]
mod worktrees_verbs;

#[path = "workspaces_verbs.rs"]
mod workspaces_verbs;

#[path = "outage_direct_input.rs"]
mod outage_direct_input;

// 4.1: upstream keep-set render-test parity suite. The harness lives in `parity/mod.rs`, so
// nextest lists every ported test as `parity::<module>::<name>`.
#[path = "parity/mod.rs"]
mod parity;

#[path = "placed_agent.rs"]
mod placed_agent;

#[path = "project_flows.rs"]
mod project_flows;

#[path = "proxy_promotion.rs"]
mod proxy_promotion;

#[path = "reconciliation.rs"]
mod reconciliation;

#[path = "roster_machines.rs"]
mod roster_machines;

#[path = "row_states.rs"]
mod row_states;

#[path = "screens.rs"]
mod screens;

#[path = "select_live_switch.rs"]
mod select_live_switch;

#[path = "sidebar_model.rs"]
mod sidebar_model;

#[path = "source_size.rs"]
mod source_size;

#[path = "splash.rs"]
mod splash;

#[path = "early_workspace_events.rs"]
mod early_workspace_events;

#[path = "startup.rs"]
mod startup;

#[path = "startup_latency.rs"]
mod startup_latency;

#[path = "startup_stages.rs"]
mod startup_stages;

#[path = "teardown.rs"]
mod teardown;

#[path = "terminal_links.rs"]
mod terminal_links;

#[path = "terminal_naming.rs"]
mod terminal_naming;

#[path = "theme.rs"]
mod theme;

#[path = "theme_catalog.rs"]
mod theme_catalog;

#[path = "turn_status.rs"]
mod turn_status;

#[path = "ui_carve_guard.rs"]
mod ui_carve_guard;

#[path = "v1a_goldens.rs"]
mod v1a_goldens;

#[path = "v1b_install_rtk.rs"]
mod v1b_install_rtk;

#[path = "workspace.rs"]
mod workspace;

#[path = "workspace_rows.rs"]
mod workspace_rows;

#[path = "ws_golden.rs"]
mod ws_golden;
