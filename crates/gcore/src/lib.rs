//! Shared primitives for Gobby CLI tools.
//!
//! The baseline crate stays dependency-light for consumers that only need
//! project discovery, bootstrap config, daemon URLs, and shared foundation
//! vocabulary. Datastore and indexing adapters sit behind Cargo feature gates
//! so small binaries do not inherit services they never call.

// Always available - existing modules.
pub mod api_key_format;
pub mod bootstrap;
pub mod capabilities;
pub mod cli_contract;
pub mod daemon_url;
pub mod database_concurrency;
pub mod domain_error;
#[cfg(all(unix, feature = "child-process"))]
pub mod git_checkout;
#[cfg(feature = "child-process")]
pub mod git_child;
pub mod process_identity;
pub mod project;
pub mod protocol_text;

// Always available - lightweight foundation modules.
#[cfg(feature = "acp-client")]
pub mod acp;
pub mod activation;
pub mod agent_build;
pub mod agy_tools;
pub mod ai_context;
pub mod ai_types;
pub mod casefold;
#[cfg(feature = "postgres-pool")]
pub mod checkout_admission;
#[cfg(unix)]
pub mod checkout_paths;
#[cfg(feature = "child-process")]
pub mod child;
pub mod config;
pub mod degradation;
pub mod dependencies;
pub mod deployment;
#[cfg(unix)]
pub mod descriptor_seal;
pub mod distribution;
pub mod durable_file;
#[cfg(feature = "postgres-pool")]
pub mod embedding_generation;
pub mod files_home;
pub mod grant;
#[cfg(unix)]
pub mod held_directory;
mod home;
pub mod host_usage;
#[cfg(feature = "postgres")]
pub mod hub_identity;
pub mod install;
pub mod installed_set;
pub mod invisible_unicode;
pub mod json;
pub mod landing_freeze;
#[cfg(feature = "postgres")]
mod libpq;
#[cfg(feature = "postgres")]
pub mod local_api_key;
pub mod local_token;
pub mod loopback;
pub mod machine;
pub mod markdown;
pub mod mcp;
#[cfg(feature = "mcp-canonical")]
pub mod mcp_canonical;
pub mod mermaid;
#[cfg(all(test, unix))]
pub(crate) mod mid_spawn;
pub mod pid_file;
pub mod posix_glob;
pub mod presence;
pub mod progress;
pub mod project_metadata;
pub mod provider_hook_config;
pub mod pydantic_int;
pub mod pyyaml;
pub mod redaction;
#[cfg(unix)]
pub mod service_manager;
pub mod session_credential;
pub mod shell_credit;
pub mod startup_step;
pub mod tailscale;
#[cfg(feature = "tar-reader")]
pub mod tar;
pub mod telemetry;
pub mod token_budget;
pub mod tool_error_text;
pub mod tool_outcomes;
pub mod tool_results;
pub mod version_pins;
#[cfg(windows)]
mod windows_security;
pub mod workflow_export;
pub mod write_fence;

pub use home::HomeUnresolved;
/// Resolve a supplied `GOBBY_HOME` value using Python's home and tilde rules.
/// A relative result stays relative. This function does not access the resolved path.
pub use home::python_gobby_home;

/// Resolve this process's Gobby home from `GOBBY_HOME` and the user home.
pub fn gobby_home() -> anyhow::Result<std::path::PathBuf> {
    let configured = std::env::var_os("GOBBY_HOME");
    python_gobby_home(configured.as_deref()).map_err(Into::into)
}

#[cfg(test)]
mod gobby_home_tests {
    use std::path::PathBuf;
    use std::process::Command;

    #[test]
    fn gobby_home_matches_python_environment() {
        const EXPECTED: &str = "GOBBY_TEST_EXPECTED_HOME";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            assert_eq!(super::gobby_home().unwrap(), PathBuf::from(expected));
            return;
        }

        let home = tempfile::tempdir().unwrap();
        let absolute = home.path().join("custom");
        for (configured, expected) in [
            (None, home.path().join(".gobby")),
            (Some("".as_ref()), home.path().join(".gobby")),
            (Some(" \t\u{2003}".as_ref()), home.path().join(".gobby")),
            (Some("~".as_ref()), home.path().to_owned()),
            (Some("~/custom".as_ref()), absolute.clone()),
            (Some(absolute.as_os_str()), absolute.clone()),
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "gobby_home_tests::gobby_home_matches_python_environment",
                ])
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env(EXPECTED, expected);
            match configured {
                Some(value) => child.env("GOBBY_HOME", value),
                None => child.env_remove("GOBBY_HOME"),
            };
            let result = child.output().unwrap();
            assert!(
                result.status.success(),
                "GOBBY_HOME={configured:?}: {}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            );
        }
    }
}

// Feature-gated modules.
#[cfg(feature = "ai")]
pub mod ai;

#[cfg(feature = "break-glass")]
pub mod break_glass;

mod constant_time;
pub use constant_time::constant_time_eq;

mod random_token;

#[cfg(feature = "hook-ledger")]
pub mod hook_ledger;

#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "daemon-git")]
pub mod daemon_git;

#[cfg(feature = "postgres-pool")]
pub mod postgres_pool;
#[cfg(feature = "postgres-pool")]
pub mod project_fence;
#[cfg(feature = "postgres-pool")]
pub mod session_lineage;
#[cfg(feature = "postgres-pool")]
pub mod session_skills;
#[cfg(feature = "postgres-pool")]
pub mod session_variables;

#[cfg(feature = "postgres")]
pub mod schema;

#[cfg(feature = "falkor")]
pub mod falkor;

#[cfg(feature = "qdrant")]
pub mod qdrant;

#[cfg(feature = "indexing")]
pub mod indexing;

#[cfg(feature = "search")]
pub mod search;

#[cfg(feature = "graph-analytics")]
pub mod graph_analytics;

#[cfg(feature = "route-family")]
pub mod admission;
#[cfg(feature = "route-family")]
pub mod capability_signing_key;
#[cfg(feature = "route-family")]
pub mod capability_token;
#[cfg(feature = "route-family")]
pub mod comms_mirror_read;
#[cfg(feature = "route-family")]
pub mod family;
#[cfg(feature = "route-family")]
pub mod periodic;
#[cfg(feature = "route-family")]
pub mod recovery_step;
#[cfg(feature = "route-family")]
pub mod route_family;
#[cfg(feature = "route-family")]
pub mod session_ref;
pub mod signed_request;
#[cfg(feature = "route-family")]
pub mod validation_detection;
#[cfg(feature = "route-family")]
pub mod voice;

#[cfg(any(test, feature = "vite-process"))]
pub mod vite_process;

#[cfg(feature = "webhook-transport")]
pub mod webhook_transport;

pub mod windows_path;

#[cfg(test)]
pub(crate) mod test_http;
#[cfg(test)]
pub(crate) mod test_log;
