//! One-shot subcommands that the operator verbs start.
//!
//! `gclient` holds no datastore connection, so work that needs the hub or a hub secret runs
//! here. The help hides these names because operators use the `gobby` verbs, but a person or an
//! agent can start any of them directly. Each one that changes something therefore asks for its
//! caller's admission itself, after its arguments parse and before it opens the hub or docker.
//!
//! Each subcommand owns one module with its `Options` and
//! `pub fn run(options: Options, caller: Caller) -> i32`, which returns the exit code. A module
//! prints its own errors, as fixed texts: the text of a pool, driver or PostgreSQL error can
//! hold the hub's address or row values.

mod auth_credentials;
pub mod build_sweep;
pub mod content_sync;
pub mod datastores;
mod files_migrate;
pub mod handoff_guard;
pub mod hub_backup;
pub mod managed_services;
mod memory_backup;
pub mod memory_restore;
pub mod pack;
pub mod pipeline_catalog;
pub mod postgres_admin;
pub mod postgres_backup;
pub mod project_init;
mod provider_hook_settings;
#[cfg(test)]
mod rtk_install;
pub mod secrets;
mod srt_install;
pub mod start_proof;
pub mod status_read;
pub mod stop_signal;
mod tasks_backup;
pub mod token_ledger;
pub mod ui;

use clap::Subcommand;
use gobby_core::local_token::AGENT_API_TOKEN_ENV;

/// What `main` learned about its caller before it removed the inherited identity.
///
/// The agent API token is one of the markers of a spawned seat, and the only one that `main`
/// removes. The others are still in the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    agent_token_present: bool,
}

impl Caller {
    /// Reads whether the environment holds an agent token. Call it before the token is removed.
    /// The value itself is not kept.
    pub fn capture() -> Self {
        Self::with_agent_token(
            std::env::var_os(AGENT_API_TOKEN_ENV)
                .is_some_and(|token| !token.to_string_lossy().trim().is_empty()),
        )
    }

    /// A caller whose token was, or was not, present.
    pub const fn with_agent_token(agent_token_present: bool) -> Self {
        Self {
            agent_token_present,
        }
    }

    pub const fn agent_token_present(self) -> bool {
        self.agent_token_present
    }
}

#[derive(Debug, Subcommand)]
pub enum Oneshot {
    /// Reset the installed user's web password using stdin.
    #[command(hide = true)]
    AuthCredentials,
    /// Report whether a pending handoff blocks a daemon stop.
    #[command(hide = true)]
    HandoffGuard(handoff_guard::Options),
    /// Stop a daemon whose shutdown route is unavailable.
    #[command(hide = true)]
    StopSignal(stop_signal::Options),
    /// Prove that a daemon start would succeed.
    #[command(hide = true)]
    StartProof(start_proof::Options),
    /// Print the hub's status rows.
    #[command(hide = true)]
    StatusRead(status_read::Options),
    /// Print the installed pipeline catalog visible to a local checkout.
    #[command(hide = true)]
    PipelineCatalog(pipeline_catalog::Options),
    /// Print retained token event ledger statistics.
    #[command(hide = true)]
    TokenLedgerStats(token_ledger::StatsOptions),
    /// Audit or repair the token event ledger from session transcripts.
    #[command(hide = true)]
    TokenLedgerAudit(token_ledger::AuditOptions),
    /// Repair indexes, and list or revoke scoped roles.
    #[command(hide = true)]
    PostgresAdmin(postgres_admin::Options),
    /// Start, stop, install or report the managed datastore services.
    #[command(hide = true)]
    ManagedServices(managed_services::Options),
    /// Write a machine-local memory backup.
    #[command(hide = true)]
    MemoryBackup(memory_backup::Options),
    /// Back up or restore the hub database.
    #[command(hide = true)]
    PostgresBackup(postgres_backup::Options),
    /// Write a machine-local task backup.
    #[command(hide = true)]
    TasksBackup(tasks_backup::Options),
    /// Move leftover hub files into the provisioned files home.
    #[command(hide = true)]
    FilesMigrate,
    /// Inspect or modify the offline secret store.
    #[command(hide = true)]
    Secrets(secrets::Options),
    /// Expose the datastores, or rotate a datastore password.
    #[command(hide = true)]
    Datastores(datastores::Options),
    /// Print the two effective settings used by the provider hook installer.
    #[command(hide = true)]
    ProviderHookSettings,
    /// Verify the managed SRT installation and restage runner-only drift.
    #[command(hide = true)]
    SrtInstall,
    /// Back up every hub datastore, or restore one backup.
    #[command(hide = true)]
    HubBackup(hub_backup::Options),
    /// Report or remove eligible Cargo build artifacts.
    #[command(hide = true)]
    BuildSweep(build_sweep::Options),
    /// Write an archive of this installation.
    #[command(hide = true)]
    Pack(pack::Options),
    /// Restore an archive of an installation.
    #[command(hide = true)]
    Unpack(pack::UnpackOptions),
    /// Publish the bundled content and the user's own templates to the hub.
    #[command(hide = true)]
    ContentSync(content_sync::Options),
    /// Restore a local memory backup through the hub's write fence.
    #[command(hide = true)]
    MemoryRestore(memory_restore::Options),
    /// Register a checkout as a project and index its code.
    #[command(hide = true)]
    ProjectInit(project_init::Options),
    /// Change or report the web UI's exposures, or print its settings.
    #[command(hide = true)]
    Ui(ui::Options),
}

impl Oneshot {
    /// Runs the subcommand and returns its exit code.
    pub fn run(self, caller: Caller) -> i32 {
        match self {
            Self::AuthCredentials => auth_credentials::run(caller),
            Self::HandoffGuard(options) => handoff_guard::run(options, caller),
            Self::StopSignal(options) => stop_signal::run(options, caller),
            Self::StartProof(options) => start_proof::run(options, caller),
            Self::StatusRead(options) => status_read::run(options, caller),
            Self::PipelineCatalog(options) => pipeline_catalog::run(options),
            Self::TokenLedgerStats(options) => token_ledger::stats(options),
            Self::TokenLedgerAudit(options) => token_ledger::audit(options),
            Self::PostgresAdmin(options) => postgres_admin::run(options, caller),
            Self::ManagedServices(options) => managed_services::run(options, caller),
            Self::MemoryBackup(options) => memory_backup::run(options, caller),
            Self::PostgresBackup(options) => postgres_backup::run(options, caller),
            Self::TasksBackup(options) => tasks_backup::run(options, caller),
            Self::FilesMigrate => files_migrate::run(),
            Self::Secrets(options) => secrets::run(options),
            Self::Datastores(options) => datastores::run(options, caller),
            Self::ProviderHookSettings => provider_hook_settings::run(caller),
            Self::SrtInstall => srt_install::run(caller),
            Self::HubBackup(options) => hub_backup::run(options, caller),
            Self::BuildSweep(options) => build_sweep::run(options, caller),
            Self::Pack(options) => pack::run(options, caller),
            Self::Unpack(options) => pack::run_unpack(options, caller),
            Self::ContentSync(options) => content_sync::run(options, caller),
            Self::MemoryRestore(options) => memory_restore::run(options, caller),
            Self::ProjectInit(options) => project_init::run(options, caller),
            Self::Ui(options) => ui::run(options, caller),
        }
    }
}
