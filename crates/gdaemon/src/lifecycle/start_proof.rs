//! The Rust start proof: the start half of a restart, proven before anything stops, as Python's
//! `restart_start_refusal` proves it (`src/gobby/cli/daemon_preflight.py:38-116`).
//!
//! The route proves the installed set without a checkout pin or runner restage.
//! The operator one-shot also supports checkout pins, candidate binaries and runner restaging.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use gobby_core::agent_build::validate_build_root;
use gobby_core::bootstrap::{RunMode, read_hub_database_bootstrap_file, runtime_bootstrap_path};
use gobby_core::installed_set::{self, OUTPUT_LIMIT, exit_code, native_bin_name};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::admin_lifecycle::ports::{PortUnavailable, StartProofPort};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::nodes::agents::sandbox::runtime::verify_srt_installation;
use crate::pipeline_host::recovery;
use crate::serve::pipeline_runtime_owner;

mod candidate;
mod config;

const DATABASE_URL_ENV: &str = "GOBBY_DATABASE_URL";
const EXPECTED_IDENTITY_ENV: &str = "GOBBY_EXPECTED_SCHEMA_IDENTITY";
/// `EX_TEMPFAIL`: gdaemon's answer for a hub it cannot reach now.
const TEMPORARY_EXIT: i32 = 75;
const ONESHOT_SCHEMA_TIMEOUT: Duration = Duration::from_secs(300);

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
            bootstrap_path: runtime_bootstrap_path(home),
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
            run_schema(&gdaemon, command, &url, false).await?;
        }
        Ok(())
    }
}

/// Runs after local operator admission. The admin restart port keeps its own proof.
pub(crate) async fn prove_oneshot(
    checkout: Option<PathBuf>,
    candidate_binary: Option<PathBuf>,
    expected_identity: Option<String>,
) -> Result<(), String> {
    let home = gobby_core::gobby_home().ok();
    prove_oneshot_at(
        home.clone(),
        home.as_deref().map(runtime_bootstrap_path),
        installed_set::native_bin_dir(),
        checkout,
        candidate_binary,
        expected_identity,
    )
    .await
}

async fn prove_oneshot_at(
    home: Option<PathBuf>,
    bootstrap_path: Option<PathBuf>,
    bin_dir: Option<PathBuf>,
    checkout: Option<PathBuf>,
    candidate_binary: Option<PathBuf>,
    expected_identity: Option<String>,
) -> Result<(), String> {
    let candidate_mode = candidate_binary.is_some();
    let (binary, url) = blocking(move || {
        prepare_oneshot(
            home.as_deref(),
            bootstrap_path.as_deref(),
            bin_dir.as_deref(),
            checkout.as_deref(),
            candidate_binary,
            expected_identity.as_deref(),
        )
    })
    .await??;
    for command in ["plan", "preflight"] {
        run_oneshot_schema(&binary, command, &url, ONESHOT_SCHEMA_TIMEOUT).await?;
    }
    if candidate_mode {
        blocking(move || config::verify_catalog_cluster(&url)).await??;
    }
    Ok(())
}

async fn run_oneshot_schema(
    binary: &Path,
    command: &str,
    url: &str,
    deadline: Duration,
) -> Result<(), String> {
    tokio::time::timeout(deadline, run_schema(binary, command, url, true))
        .await
        .map_err(|_| {
            format!(
                "gdaemon schema {command} timed out after {} seconds; check PostgreSQL availability \
                 and retry",
                deadline.as_secs_f64()
            )
        })?
}

fn prepare_oneshot(
    home: Option<&Path>,
    bootstrap_path: Option<&Path>,
    bin_dir: Option<&Path>,
    checkout: Option<&Path>,
    candidate_binary: Option<PathBuf>,
    expected_identity: Option<&str>,
) -> Result<(PathBuf, String), String> {
    let no_url = if candidate_binary.is_some() {
        "Candidate catalog preflight requires a readable hub URL; refusing cutover"
    } else {
        NO_HUB_URL
    };
    let bootstrap_path = bootstrap_path.ok_or(no_url)?;
    let bootstrap = read_hub_database_bootstrap_file(bootstrap_path).unwrap_or_default();
    if bootstrap
        .as_ref()
        .is_some_and(|bootstrap| bootstrap.mode == RunMode::Node)
    {
        return Err(NODE_REFUSAL.to_owned());
    }
    if let Some(bootstrap) = &bootstrap {
        let activation = activation_plan(FAMILIES, &bootstrap.front_door.routes);
        pipeline_runtime_owner(&activation, recovery::CUT_ACTIVE)
            .map_err(|failure| failure.family.to_owned())?;
    }
    let binary = prepare_local(bin_dir, checkout, candidate_binary, expected_identity)?;

    let url = bootstrap
        .and_then(|bootstrap| bootstrap.database_url)
        .filter(|url| !url.is_empty())
        .ok_or(no_url)?;
    let config = config::read(&url)?;
    validate_build_root(config.build_root.as_deref())
        .map_err(|error| format!("agent_build.build_root is invalid: {error}"))?;
    if config.sandbox_enabled {
        let home = home.ok_or("the Gobby home is unavailable")?;
        restage_and_verify(home)
            .map_err(|error| format!("Managed SRT sandbox preflight failed: {error}"))?;
    }
    Ok((binary, url))
}

pub(crate) fn prove_local_only(checkout: &Path) -> Result<(), String> {
    let home = gobby_core::gobby_home().map_err(|_| "the Gobby home is unavailable")?;
    let path = runtime_bootstrap_path(&home);
    let bin_dir = installed_set::native_bin_dir();
    prove_local_at(&path, bin_dir.as_deref(), checkout)
}

fn prove_local_at(path: &Path, bin_dir: Option<&Path>, checkout: &Path) -> Result<(), String> {
    let bootstrap = gobby_core::bootstrap::private::read(path)
        .map_err(|error| format!("Invalid bootstrap.yaml: {error}"))?;
    if bootstrap.mode == RunMode::Node {
        return Err(NODE_REFUSAL.to_owned());
    }
    let checkout = checkout
        .canonicalize()
        .map_err(|error| format!("Could not resolve startup checkout: {error}"))?;
    let root = checkout
        .ancestors()
        .find(|directory| directory.join(".git").exists())
        .unwrap_or(&checkout);
    prepare_local(bin_dir, Some(root), None, None).map(|_| ())
}

pub(crate) fn verify_enabled_start_srt(home: &Path, url: &str) -> Result<(), String> {
    if config::read(url)?.sandbox_enabled {
        verify_srt_installation(home)
            .map_err(|error| format!("Managed SRT sandbox preflight failed: {error}"))?;
    }
    Ok(())
}

fn prepare_local(
    bin_dir: Option<&Path>,
    checkout: Option<&Path>,
    candidate_binary: Option<PathBuf>,
    expected_identity: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(checkout) = checkout {
        candidate::check_worktree(checkout)?;
    }

    let (binary, identity) = match candidate_binary {
        Some(binary) => {
            let identity = candidate::candidate_identity(&binary, expected_identity)?;
            (binary, Some(identity))
        }
        None => {
            let bin_dir =
                bin_dir.ok_or("the native binary installation directory is unavailable")?;
            let installed = installed_set::collect(bin_dir);
            if let Some(refusal) = installed.refusal() {
                return Err(refusal);
            }
            (
                bin_dir.join(native_bin_name("gdaemon")),
                installed.pin_identity,
            )
        }
    };
    if let Some(checkout) = checkout {
        candidate::check_checkout_pin(checkout, identity.as_ref())?;
    }

    Ok(binary)
}

fn restage_and_verify(
    home: &Path,
) -> Result<(), crate::nodes::agents::sandbox::runtime::SandboxError> {
    #[cfg(unix)]
    return crate::nodes::agents::sandbox::runtime::restage_srt_installation(home);
    #[cfg(not(unix))]
    verify_srt_installation(home).map(|_| ())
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
async fn run_schema(
    gdaemon: &Path,
    command: &str,
    url: &str,
    fixed_errors: bool,
) -> Result<(), String> {
    if !gdaemon.is_file() {
        return Err(format!(
            "gdaemon is required to schema {command}; run `gobby install` to install it"
        ));
    }
    let launch_failed = |error: std::io::Error| {
        if fixed_errors {
            "Failed to launch gdaemon: schema subprocess error".to_owned()
        } else {
            format!("Failed to launch gdaemon: {error}")
        }
    };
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
    let detail = if fixed_errors {
        format!("exit status {code}")
    } else {
        [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|text| !text.is_empty())
            .map_or_else(|| format!("exit status {code}"), str::to_owned)
    };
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs::{self, Permissions};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::time::Duration;

    use anyhow::Result;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
    use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

    #[cfg(unix)]
    use super::{installed_set, native_bin_name, prove_oneshot_at, run_oneshot_schema};

    #[cfg(unix)]
    #[tokio::test]
    async fn start_proof_refuses_native_pipeline_route_while_recovery_is_dormant() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let bootstrap = fixture.path().join("bootstrap.yaml");
        fs::write(
            &bootstrap,
            "front_door:\n  routes:\n    pipelines: native\n",
        )?;
        fs::set_permissions(&bootstrap, Permissions::from_mode(0o600))?;

        let result = prove_oneshot_at(
            Some(fixture.path().to_owned()),
            Some(bootstrap),
            None,
            None,
            None,
            None,
        )
        .await;

        assert_eq!(result, Err("pipelines".to_owned()));
        Ok(())
    }

    pub(super) fn migrated_proof_database() -> Result<RunDatabase> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let identity = schema_identity();
        Ok(start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oneshot_schema_times_out() {
        let fixture = tempfile::tempdir().unwrap();
        let binary = fixture.path().join("slow-schema");
        fs::write(&binary, "#!/bin/sh\nexec /bin/sleep 10\n").unwrap();
        fs::set_permissions(&binary, Permissions::from_mode(0o700)).unwrap();

        let refusal = run_oneshot_schema(&binary, "plan", "unused", Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(
            refusal,
            "gdaemon schema plan timed out after 0.05 seconds; check PostgreSQL availability and retry"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_proof_refuses_a_nested_linked_checkout() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let checkout = fixture.path().join("main");
        fs::create_dir(&checkout)?;
        let worktree = fixture.path().join("linked");
        let git = |arguments: &[&str]| -> Result<()> {
            let output = std::process::Command::new("git")
                .current_dir(&checkout)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .args(["-c", "core.hooksPath=/dev/null"])
                .args(arguments)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        git(&["init"])?;
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ])?;
        git(&["worktree", "add", "--detach", "../linked"])?;
        let nested = worktree.join("crates/gdaemon");
        fs::create_dir_all(&nested)?;
        let bootstrap = fixture.path().join("bootstrap.yaml");
        fs::write(&bootstrap, "{}\n")?;
        fs::set_permissions(&bootstrap, Permissions::from_mode(0o600))?;
        let refusal = super::prove_local_at(&bootstrap, None, &nested)
            .expect_err("nested linked checkout must be refused");
        assert!(
            refusal.contains("Refusing to start the Gobby daemon from linked worktree"),
            "{refusal}"
        );
        assert!(
            refusal.contains(&*checkout.canonicalize()?.to_string_lossy()),
            "{refusal}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refusals_match_python() -> Result<()> {
        let Some(binary) = std::env::var_os("GOBBY_TEST_START_PROOF_BINARY") else {
            return Ok(());
        };
        let binary = PathBuf::from(binary);
        let database = tokio::task::spawn_blocking(migrated_proof_database).await??;
        let url = database.url().to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut client = connect_readwrite_without_grant(&url)?;
            for key in ["agent_sandbox.enabled", "web_chat_sandbox.enabled"] {
                client.execute(
                    "INSERT INTO config_store (key, value) VALUES ($1, 'false') \
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[&key],
                )?;
            }
            Ok(())
        })
        .await??;

        let fixture = tempfile::tempdir()?;
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir)?;
        let identity =
            installed_set::probe_member(&binary, "gdaemon").map_err(anyhow::Error::msg)?;
        let identity = serde_json::to_string(&identity)?;
        fs::write(bin_dir.join(installed_set::IDENTITY_STAMP_NAME), &identity)?;
        for member in installed_set::SET_MEMBERS {
            let destination = bin_dir.join(native_bin_name(member));
            if member == "gdaemon" {
                std::os::unix::fs::symlink(&binary, destination)?;
            } else {
                fs::write(
                    &destination,
                    format!("#!/bin/sh\nprintf '%s' '{identity}'\n"),
                )?;
                fs::set_permissions(&destination, Permissions::from_mode(0o700))?;
            }
        }
        let bootstrap = fixture.path().join("bootstrap.yaml");
        let hub_sentinel = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        hub_sentinel.set_nonblocking(true)?;
        fs::write(
            &bootstrap,
            format!(
                "database_url: postgresql://{}/fixture\n",
                hub_sentinel.local_addr()?
            ),
        )?;
        fs::set_permissions(&bootstrap, Permissions::from_mode(0o600))?;
        assert_eq!(
            super::prove_local_at(&bootstrap, Some(&bin_dir), fixture.path()),
            Ok(())
        );
        assert_eq!(
            hub_sentinel.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        fs::write(
            &bootstrap,
            format!("database_url: {}\n", serde_json::to_string(database.url())?),
        )?;
        let proof = || {
            prove_oneshot_at(
                Some(fixture.path().to_owned()),
                Some(bootstrap.clone()),
                Some(bin_dir.clone()),
                None,
                None,
                None,
            )
        };
        assert_eq!(proof().await, Ok(()));
        let fixture_home = fixture.path().to_path_buf();
        let url = database.url().to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            assert_eq!(super::verify_enabled_start_srt(&fixture_home, &url), Ok(()));
            let mut client = connect_readwrite_without_grant(&url)?;
            client.execute(
                "UPDATE config_store SET value = 'true' WHERE key = 'agent_sandbox.enabled'",
                &[],
            )?;
            assert!(
                super::config::read(&url)
                    .map_err(anyhow::Error::msg)?
                    .sandbox_enabled
            );
            let refusal = super::verify_enabled_start_srt(&fixture_home, &url);
            assert!(
                matches!(refusal, Err(reason) if reason.starts_with("Managed SRT sandbox preflight failed:"))
            );
            Ok(())
        })
        .await??;

        fs::write(
            &bootstrap,
            "datastore_mode: remote\nhub_daemon_url: http://hub.example.test:60887\n",
        )?;
        assert_eq!(proof().await.err().as_deref(), Some(super::NODE_REFUSAL));
        fs::write(&bootstrap, "{}\n")?;
        assert_eq!(proof().await.err().as_deref(), Some(super::NO_HUB_URL));
        Ok(())
    }
}
