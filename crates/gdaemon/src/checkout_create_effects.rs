//! The production [`CreateEffects`] of a native worktree create: the isolation marker, the
//! Cargo target link and the code-index pin.
//!
//! Dormant: nothing installs it yet.
//!
//! Ports `utils/project_context.py:433-496` and `agents/cargo_target.py:214-311`. The new
//! checkout holds branch content, and an agent may write to the source checkout, so either
//! can hold links. Every write goes through a held folder that no link was followed to
//! reach, and replaces or creates an entry without following one. Logs carry a fixed step
//! name and the I/O error kind, never file content, Git output or a path's target.
//!
//! Declared differences from Python: source metadata is refused when it is linked outside
//! the source, not a regular file, over 1 MiB, or names another project; a linked `.gobby`
//! in the checkout is refused; a copied `project.json` is owner-only; the marker is always
//! rewritten; the tracked `project.json` restore and the re-pointing of an older `target`
//! link are left out, since a fresh checkout needs neither; and the Cargo target is skipped
//! for a linked cache folder or an owner file that does not name this checkout, and its
//! exclude line for an `info/exclude` that is linked, not a regular file or over 1 MiB.

use std::ffi::OsStr;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gobby_agents::effects::CreateEffects;
use gobby_core::config::exact_key_default;
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::agent_effects::cargo_target::build_root;
use crate::hook_handlers::worktree::setup::{IndexPin, resolve_gcode};
use crate::nodes::agents::sandbox::{checkout_component, safe_component};
use crate::provider_project_hooks::files::{Directory, Kind, ProjectFiles};

/// The most bytes read of a file an agent may have written.
pub(crate) const READ_LIMIT: u64 = 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const INDEXING_KEY: &str = "code_index.enabled";

const PROJECT_JSON: &str = "project.json";
const MARKER_JSON: &str = "isolation.json";
const TARGET: &str = "target";
/// Inside each Cargo target folder, naming the checkout it belongs to.
pub(crate) const OWNER_FILE: &str = ".gobby-checkout";

pub struct CheckoutCreateEffects {
    home: PathBuf,
    pool: Arc<Pool>,
}

impl CheckoutCreateEffects {
    pub fn new(home: PathBuf, pool: Arc<Pool>) -> Self {
        Self { home, pool }
    }

    /// Whether code indexing is on: the stored value, else the contract default.
    async fn indexing_enabled(&self) -> Result<bool> {
        let conn = self.pool.get().await?;
        let stored: Option<String> = conn
            .query_opt(
                "SELECT value FROM config_store WHERE key = $1",
                &[&INDEXING_KEY],
            )
            .await?
            .map(|row| row.try_get(0))
            .transpose()?;
        match stored {
            Some(text) => Ok(serde_json::from_str(&text)?),
            None => exact_key_default(INDEXING_KEY)
                .and_then(Value::as_bool)
                .context("code indexing has no default"),
        }
    }
}

impl CreateEffects for CheckoutCreateEffects {
    fn isolation_marker(
        &self,
        project: Uuid,
        source_root: &Path,
        checkout: &Path,
        base_commit: &str,
    ) -> BoxFut<'_, Result<(), String>> {
        let failed = format!(
            "Failed to write isolation marker in isolated environment {}",
            checkout.display()
        );
        let (home, pool) = (self.home.clone(), Arc::clone(&self.pool));
        let (source, checkout) = (source_root.to_path_buf(), checkout.to_path_buf());
        let base_commit = base_commit.to_owned();
        Box::pin(async move {
            let written = tokio::task::spawn_blocking(move || {
                if !write_marker(project, &source, &checkout, &base_commit)? {
                    return Ok(());
                }
                // Never fatal: a checkout without the link builds in its own folder.
                if checkout.join("Cargo.toml").is_file()
                    && let Err(error) = link_target(&home, &pool, project, &source, &checkout)
                {
                    log_failure("Cargo target link", &error);
                }
                anyhow::Ok(())
            })
            .await
            .unwrap_or_else(|error| Err(error.into()));
            written.map_err(|error| {
                log_failure("isolation marker", &error);
                failed
            })
        })
    }

    fn pin(&self, checkout: &Path) -> BoxFut<'_, Result<(), String>> {
        let checkout = checkout.to_path_buf();
        Box::pin(async move {
            let indexing_enabled = self.indexing_enabled().await.map_err(|error| {
                log_failure("code index configuration", &error);
                "code index configuration is unavailable".to_owned()
            })?;
            let path = std::env::var("PATH").ok();
            IndexPin {
                indexing_enabled,
                gcode: resolve_gcode(Some(&self.home.join("bin")), path.as_deref()),
                env: std::env::vars_os().collect(),
                timeout: IndexPin::DEFAULT_TIMEOUT,
            }
            .pin(&checkout)
            .await
            .map_err(|failure| failure.0)
        })
    }
}

fn log_failure(step: &'static str, error: &anyhow::Error) {
    let kind = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .map(io::Error::kind);
    tracing::warn!(step, ?kind, "worktree create step failed");
}

/// Write the marker, and copy the project metadata when the checkout has none. False, with
/// nothing written, when the source has no project metadata.
fn write_marker(project: Uuid, source: &Path, checkout: &Path, base_commit: &str) -> Result<bool> {
    let relative = Path::new(".gobby").join(PROJECT_JSON);
    // A dangling link reads as absent, as it does to Python.
    if !source.join(&relative).exists() {
        return Ok(false);
    }
    let Some(metadata) = ProjectFiles::new(source)?.read_bounded(&relative, READ_LIMIT)? else {
        return Ok(false);
    };
    let parsed: Value = serde_json::from_slice(&metadata)?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .context("source project metadata has no id")?;
    if id.parse::<Uuid>().ok() != Some(project) {
        bail!("source project metadata names another project");
    }

    let gobby = ProjectFiles::new(checkout)?.real_directory(Path::new(".gobby"))?;
    let name = OsStr::new(PROJECT_JSON);
    let absent = match gobby.kind(name)? {
        None => true,
        Some(Kind::Link) => !gobby.path.join(name).exists(),
        Some(_) => false,
    };
    if absent {
        gobby.replace(name, &metadata)?;
    }

    let source = source.canonicalize()?;
    let source = source.to_str().context("source path is not UTF-8")?;
    let marker = json!({
        "parent_project_path": source,
        "parent_project_id": id,
        "base_commit": base_commit,
        "ancestor_checkout_path": source,
        "ancestor_checkout_identity": id,
    });
    let name = OsStr::new(MARKER_JSON);
    if matches!(gobby.kind(name)?, Some(Kind::Directory | Kind::Other)) {
        bail!("the isolation marker is not a file");
    }
    gobby.replace(name, format!("{marker:#}\n").as_bytes())?;
    Ok(true)
}

/// Link `<checkout>/target` to the checkout's own folder under the build root, and hide the
/// link from Git. Anything already at `target` is left alone.
fn link_target(
    home: &Path,
    pool: &Pool,
    project: Uuid,
    source: &Path,
    checkout: &Path,
) -> Result<()> {
    let held = ProjectFiles::new(checkout)?.real_directory(Path::new(""))?;
    let target = OsStr::new(TARGET);
    if held.kind(target)?.is_some() {
        return Ok(());
    }
    let build_root = build_root(home, pool)?;
    std::fs::create_dir_all(&build_root)?;
    let folder = ProjectFiles::new(&build_root)?.real_directory(
        &Path::new("cargo-target-v2")
            .join(safe_component(&project.to_string(), 80, "unknown-project"))
            .join(checkout_component(checkout)),
    )?;
    claim_folder(&folder, &held.path)?;
    held.symlink(&folder.path, target)?;
    exclude_target(source)
}

/// Name `checkout` in the folder's owner file, or require that the file already does.
pub(crate) fn claim_folder(folder: &Directory, checkout: &Path) -> Result<()> {
    let name = OsStr::new(OWNER_FILE);
    let owner = checkout.as_os_str().as_encoded_bytes();
    match folder.read(name, READ_LIMIT) {
        Ok(held) if held == owner => Ok(()),
        #[cfg(windows)]
        Ok(held) if std::str::from_utf8(&held).is_err() => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the Cargo target owner receipt has an unsupported path encoding",
        )
        .into()),
        Ok(_) => bail!("the Cargo target folder belongs to another checkout"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(folder.replace(name, owner)?),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_raw_cache_receipt_refuses_without_changing_owner() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let directory = ProjectFiles::new(temp.path())?.real_directory(Path::new(""))?;
    let receipt = temp.path().join(OWNER_FILE);
    let owner = b"raw Unix owner receipt\xff";
    std::fs::write(&receipt, owner)?;

    let error = claim_folder(&directory, &temp.path().join("other"))
        .expect_err("Windows must refuse the Unix receipt");
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::Unsupported)
    );
    assert_eq!(std::fs::read(receipt)?, owner);
    Ok(())
}

/// Add `/target` to the repository's `info/exclude`, shared by all its worktrees.
fn exclude_target(source: &Path) -> Result<()> {
    let output = run_git(
        source,
        &["rev-parse".into(), "--git-common-dir".into()],
        None,
        GIT_TIMEOUT,
    )?;
    if output.status != GitExit::Code(0) {
        bail!("the repository has no common folder");
    }
    let mut common = output.stdout;
    if common.ends_with(b"\n") {
        common.pop();
    }
    // Relative to the source when Git prints it so; `join` keeps an absolute path.
    #[cfg(unix)]
    let common = source.join(std::ffi::OsString::from_vec(common));
    #[cfg(windows)]
    let common = source.join(
        String::from_utf8(common)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
    );
    ProjectFiles::new(&common)?
        .real_directory(Path::new("info"))?
        .append_line(OsStr::new("exclude"), "/target", READ_LIMIT)?;
    Ok(())
}
