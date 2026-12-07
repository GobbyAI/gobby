//! The Rust start proof: the start half of a restart, proven before anything stops, as Python's
//! `restart_start_refusal` proves it (`src/gobby/cli/daemon_preflight.py:38-116`).
//!
//! `schema_apply_refusal` is left out: both of its conditions compare with the Python checkout.
//! The installed binary's own `schema plan` refuses a hub that is ahead of it. Nothing is
//! restaged either: a drifted SRT runner fails its verification, under the same wrapper text.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use gobby_core::agent_build::validate_build_root;
use gobby_core::bootstrap::{RunMode, read_hub_database_bootstrap_file};
use gobby_core::installed_set::{self, OUTPUT_LIMIT, exit_code, native_bin_name};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::admin_lifecycle::ports::{PortUnavailable, StartProofPort};
use crate::nodes::agents::sandbox::runtime::verify_srt_installation;

const DATABASE_URL_ENV: &str = "GOBBY_DATABASE_URL";
const EXPECTED_IDENTITY_ENV: &str = "GOBBY_EXPECTED_SCHEMA_IDENTITY";
/// `EX_TEMPFAIL`: gdaemon's answer for a hub it cannot reach now.
const TEMPORARY_EXIT: i32 = 75;

const NODE_REFUSAL: &str = "datastore_mode: remote is a node; a node runs no Python daemon and \
     never takes the hub lease. See docs/guides/shared-stack.md (Client setup).";
const NO_HUB_URL: &str = "Schema data preflight requires a readable hub URL; refusing restart";
const NO_CONFIG_SERVICE: &str = "start proof is unavailable: no config service";

/// The configuration values the proof judges. An error is the text of a failed read.
pub trait ProofConfig: Send + Sync {
    fn build_root(&self) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// `agent_sandbox.enabled || web_chat_sandbox.enabled`.
    fn sandbox_enabled(&self) -> BoxFuture<'_, Result<bool, String>>;
}

/// The configuration of a form with no config service: every read fails, so the proof refuses.
struct NoConfigService;

impl ProofConfig for NoConfigService {
    fn build_root(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async { Err(NO_CONFIG_SERVICE.to_owned()) })
    }

    fn sandbox_enabled(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { Err(NO_CONFIG_SERVICE.to_owned()) })
    }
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
        Box::pin(async {
            // A schema child is killed with the proof it belongs to. A blocking step ends by
            // itself: each member probe has its own bound.
            let proven = tokio::time::timeout(self.bound, self.prove()).await;
            Ok(match proven {
                Ok(proven) => proven.err(),
                Err(_) => Some(format!(
                    "start proof did not finish within {}s",
                    self.bound.as_secs()
                )),
            })
        })
    }
}

impl RustStartProof {
    /// The proof of a form with no config service; it fails closed.
    pub fn without_config(home: &Path, bin_dir: PathBuf) -> Self {
        Self {
            home: home.to_owned(),
            bin_dir,
            bootstrap_path: home.join("bootstrap.yaml"),
            config: Arc::new(NoConfigService),
            bound: Duration::from_secs(60),
        }
    }

    /// Python's steps in Python's order; an error is the refusal.
    async fn prove(&self) -> Result<(), String> {
        let path = self.bootstrap_path.clone();
        // An unreadable bootstrap is no refusal at the node step; the hub URL step refuses it.
        let bootstrap =
            blocking(move || read_hub_database_bootstrap_file(&path).unwrap_or_default()).await?;
        if bootstrap
            .as_ref()
            .is_some_and(|bootstrap| bootstrap.mode == RunMode::Node)
        {
            return Err(NODE_REFUSAL.to_owned());
        }

        let bin_dir = self.bin_dir.clone();
        if let Some(refusal) = blocking(move || installed_set::collect(&bin_dir).refusal()).await? {
            return Err(refusal);
        }

        let invalid_root = |error| format!("agent_build.build_root is invalid: {error}");
        let build_root = self.config.build_root().await.map_err(invalid_root)?;
        blocking(move || validate_build_root(build_root.as_deref()))
            .await?
            .map_err(invalid_root)?;

        let srt_failed = |error| format!("Managed SRT sandbox preflight failed: {error}");
        if self.config.sandbox_enabled().await.map_err(srt_failed)? {
            let home = self.home.clone();
            blocking(move || verify_srt_installation(&home))
                .await?
                .map_err(|error| srt_failed(error.to_string()))?;
        }

        let url = bootstrap
            .and_then(|bootstrap| bootstrap.database_url)
            .filter(|url| !url.is_empty())
            .ok_or(NO_HUB_URL)?;
        let gdaemon = self.bin_dir.join(native_bin_name("gdaemon"));
        for command in ["plan", "preflight"] {
            run_schema(&gdaemon, command, &url).await?;
        }
        Ok(())
    }
}

/// Runs `step` on a blocking thread.
async fn blocking<T: Send + 'static>(
    step: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(step)
        .await
        .map_err(|error| format!("start proof failed: {error}"))
}

/// `gdaemon schema {command}` on the hub, with Python's texts (`schema_contract.py:97-200`).
async fn run_schema(gdaemon: &Path, command: &str, url: &str) -> Result<(), String> {
    if !gdaemon.is_file() {
        return Err(format!(
            "gdaemon is required to schema {command}; run `gobby install` to install it"
        ));
    }
    let launch_failed = |error: std::io::Error| format!("Failed to launch gdaemon: {error}");
    let mut child = tokio::process::Command::new(gdaemon)
        .args(["schema", command])
        .env_clear()
        .envs(child_env(std::env::vars_os(), url))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(launch_failed)?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (status, stdout, stderr) =
        tokio::try_join!(child.wait(), capture(stdout), capture(stderr)).map_err(launch_failed)?;
    if status.success() {
        return Ok(());
    }
    let code = exit_code(status);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .map_or_else(|| format!("exit status {code}"), str::to_owned);
    Err(if code == TEMPORARY_EXIT {
        format!("gdaemon schema {command} temporarily unavailable: {detail}")
    } else {
        format!(
            "gdaemon schema {command} failed: {detail}. Fix the schema inputs or the hub before \
             restarting"
        )
    })
}

/// Reads a pipe to its end and keeps its first [`OUTPUT_LIMIT`] bytes, so a chatty child never
/// blocks on a full pipe.
async fn capture(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<String> {
    let mut kept = Vec::new();
    if let Some(mut pipe) = pipe {
        (&mut pipe)
            .take(OUTPUT_LIMIT as u64)
            .read_to_end(&mut kept)
            .await?;
        tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    }
    Ok(String::from_utf8_lossy(&kept).into_owned())
}

/// The environment of a schema child: `parent` with the hub URL set and the expected schema
/// identity removed (`schema_contract.py:116-118`).
pub fn child_env(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    database_url: &str,
) -> Vec<(OsString, OsString)> {
    parent
        .into_iter()
        .filter(|(name, _)| name != DATABASE_URL_ENV && name != EXPECTED_IDENTITY_ENV)
        .chain([(DATABASE_URL_ENV.into(), database_url.into())])
        .collect()
}
