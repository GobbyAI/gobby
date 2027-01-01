//! The context extensions an adapter delivery runs with, and their production constructors.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::adapters::codex::CodexObservations;
use gobby_ingress::cwd_marker_checkout::CwdMarkerCheckoutPort;
use gobby_ingress::pipeline::receipt::ReceiptPreparation;
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_workflows::engine::driver::RuleDriver;
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use uuid::Uuid;

use super::super::hook_runtime::policy::{RegisteredTools, SessionActivation};
use crate::nodes::hooks::codex_observations::{
    CodexObservationLimits, SessionCodexObservations, ShellProofCache,
};

/// The rule pass a delivery runs through. The driver owns audit records and session
/// variables, and derives whether it may rewrite tool input from the event's source.
pub struct RulePass {
    pub driver: Arc<dyn RuleDriver>,
    pub tools: Arc<dyn RegisteredTools>,
    pub activation: Arc<dyn SessionActivation>,
    /// The composer states a rule reads. `None` answers unavailable.
    pub composer: Option<Arc<tokio::sync::Mutex<ComposerLedger>>>,
}

/// Builds the Codex observations for one delivery from its admitted scope, this hub's
/// machine id, its checked session row and the active configuration's read limits. Without
/// a row they must observe nothing. No delivery is passed, because a path in a hook is not
/// a trusted file location.
pub type CodexObservationsFactory = dyn Fn(EpochScope, Uuid, Option<&SessionRow>, CodexObservationLimits) -> Box<dyn CodexObservations>
    + Send
    + Sync;

/// The Codex observations factory, as a context extension.
pub struct CodexObservationsPort(pub Arc<CodexObservationsFactory>);

/// The production factory. It trusts only Codex's sessions directory under the OS `home`
/// (Python's `CODEX_SESSIONS_DIR`, codex_impl/client.py:35); without a home it observes nothing.
pub fn session_codex_observations(home: Option<&Path>) -> CodexObservationsPort {
    let trusted: Vec<PathBuf> = home
        .map(|home| home.join(".codex/sessions"))
        .into_iter()
        .collect();
    // One cache of verified rollout prefixes for every delivery of this process.
    let proofs = Arc::new(ShellProofCache::default());
    CodexObservationsPort(Arc::new(move |scope, hub, row, limits| {
        let roots = TranscriptRoots {
            transcript_roots: &trusted,
            // The observations never read the archive.
            archive_dir: Path::new(""),
        };
        Box::new(
            SessionCodexObservations::from_session(scope, hub, row, &roots)
                .with_limits(limits)
                .with_shell_proofs(Arc::clone(&proofs)),
        )
    }))
}

/// The trusted directories a Claude saved result may be read back under.
pub struct ClaudeProjectsRoot(pub Vec<PathBuf>);

/// Claude's default projects directory and the one from the daemon's startup environment.
/// A delivery never supplies either root.
pub fn claude_projects_root(home: Option<&Path>, configured: Option<&OsStr>) -> ClaudeProjectsRoot {
    let mut roots: Vec<_> = home
        .map(|home| home.join(".claude/projects"))
        .into_iter()
        .collect();
    if let Some(configured) = configured {
        // Match the path host's NFC conversion without decoding invalid POSIX bytes.
        #[cfg(unix)]
        let configured = {
            use std::ffi::OsString;
            use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

            let mut bytes = Vec::new();
            for chunk in configured.as_bytes().utf8_chunks() {
                bytes.extend_from_slice(gobby_runtime::pystr::nfc(chunk.valid()).as_bytes());
                bytes.extend_from_slice(chunk.invalid());
            }
            OsString::from_vec(bytes)
        };
        if let Ok(root) = std::path::absolute(Path::new(&configured).join("projects"))
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    ClaudeProjectsRoot(roots)
}

/// The one directory a Grok overflow file may be read back under, as a context extension.
/// While none is bound, every truncated Grok result stays as it arrived.
pub struct GrokSessionsRoot(pub Option<PathBuf>);

/// The production root: Grok's sessions directory under the OS `home`. A delivery never
/// names it; without a home no overflow file is read.
pub fn grok_sessions_root(home: Option<&Path>) -> GrokSessionsRoot {
    GrokSessionsRoot(home.map(|home| home.join(".grok/sessions")))
}

/// The one directory a Droid session's transcript may be read under, as a context extension.
/// While none is bound, no Droid transcript is read.
pub struct DroidSessionsRoot(pub Option<PathBuf>);

/// The production root: Droid's sessions directory under the OS `home`. A delivery never
/// names it; without a home no transcript is read.
pub fn droid_sessions_root(home: Option<&Path>) -> DroidSessionsRoot {
    DroidSessionsRoot(home.map(|home| home.join(".factory/sessions")))
}

/// The one directory an AGY conversation's transcript may be read under, as a context
/// extension. While none is bound, no AGY transcript is read.
pub struct AgyBrainRoot(pub Option<PathBuf>);

/// The production root: AGY's brain directory under the OS `home`. A delivery never names
/// it; without a home no transcript is read.
pub fn agy_brain_root(home: Option<&Path>) -> AgyBrainRoot {
    AgyBrainRoot(home.map(|home| home.join(".gemini/antigravity-cli/brain")))
}

/// The projects domain's cwd-marker checkout writer, as a context extension.
pub struct CwdMarkerCheckouts(pub Arc<dyn CwdMarkerCheckoutPort + Send>);

/// The hub's delivery receipt preparation, as a context extension.
pub struct ReceiptStore(pub Arc<dyn ReceiptPreparation>);

/// The production receipt store: the hub's own `hook_receipt_effects` over `pool`, the armed
/// serve pool, on the wall clock. Nothing binds it yet.
pub fn receipt_store(pool: Arc<Pool>) -> ReceiptStore {
    ReceiptStore(Arc::new(HubReceiptPreparation::new(
        pool,
        Arc::new(chrono::Utc::now),
    )))
}

/// The node checkout transport, until the node hook transport binds it. Every node read
/// fails closed as a closed channel.
pub struct UnboundCheckoutBackend;

impl NodeCheckoutBackend for UnboundCheckoutBackend {
    fn read(
        &mut self,
        _machine_id: Uuid,
        _request: NodeRequest,
    ) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    use super::*;
    use crate::nodes::hooks::claude_saved_results::read_saved_result;

    #[test]
    fn claude_saved_result_reads_from_the_cli_config_directory() -> anyhow::Result<()> {
        const CHILD_HOME: &str = "GOBBY_CLAUDE_SAVED_RESULT_TEST_HOME";
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            let home = PathBuf::from(home);
            let configured = std::env::var_os("CLAUDE_CONFIG_DIR");
            let roots = claude_projects_root(Some(&home), configured.as_deref());
            for folder in ["custom-claude", ".claude"] {
                let path = home
                    .join(folder)
                    .join("projects/workspace/session/tool-results/result.txt");
                assert!(
                    roots.0.iter().any(|root| {
                        read_saved_result(root, &path, 1024).is_ok_and(|text| text == folder)
                    }),
                    "saved result under {folder} was not read"
                );
            }
            let outside = home.join("outside/projects/workspace/session/tool-results/result.txt");
            assert!(
                roots
                    .0
                    .iter()
                    .all(|root| read_saved_result(root, &outside, 1024).is_err())
            );
            return Ok(());
        }

        let home = tempfile::tempdir()?;
        let home = home.path().canonicalize()?;
        let config = home.join("custom-claude");
        for folder in ["custom-claude", ".claude", "outside"] {
            let projects = home.join(folder).join("projects");
            let results = projects.join("workspace/session/tool-results");
            fs::create_dir_all(&results)?;
            fs::set_permissions(projects, fs::Permissions::from_mode(0o700))?;
            fs::write(results.join("result.txt"), folder)?;
        }
        let name = format!(
            "{}::claude_saved_result_reads_from_the_cli_config_directory",
            module_path!().split_once("::").expect("test module").1
        );
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD_HOME, &home)
            .env("HOME", &home)
            .env("CLAUDE_CONFIG_DIR", config)
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        Ok(())
    }
}
