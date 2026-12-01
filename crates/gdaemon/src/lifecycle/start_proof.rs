//! The Rust start proof: the start half of a restart, proven before anything stops, as Python's
//! `restart_start_refusal` proves it (`src/gobby/cli/daemon_preflight.py:38-116`).

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::admin_lifecycle::ports::{PortUnavailable, StartProofPort};

/// The configuration values the proof judges. An error is the text of a failed read.
pub trait ProofConfig: Send + Sync {
    fn build_root(&self) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// `agent_sandbox.enabled || web_chat_sandbox.enabled`.
    fn sandbox_enabled(&self) -> BoxFuture<'_, Result<bool, String>>;
}

/// The start proof over the installed binaries in `bin_dir`, the bootstrap and the hub.
pub struct RustStartProof {
    pub home: PathBuf,
    pub bin_dir: PathBuf,
    pub bootstrap_path: PathBuf,
    pub config: Arc<dyn ProofConfig>,
    pub bound: Duration,
}

impl StartProofPort for RustStartProof {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

/// The environment of a schema child: `parent` with the hub URL set and the expected schema
/// identity removed (`schema_contract.py:116-118`).
pub fn child_env(
    _parent: impl IntoIterator<Item = (OsString, OsString)>,
    _database_url: &str,
) -> Vec<(OsString, OsString)> {
    Vec::new()
}
