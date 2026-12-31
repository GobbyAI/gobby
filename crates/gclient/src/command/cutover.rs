//! `gobby cutover`: builds, proves and promotes the whole native binary set.

use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;

#[cfg(unix)]
use {
    self::build::Tools,
    self::promote::{recover_start, AdmittedMember, WorkspacePromotion},
    super::operator::escape_terminal_multiline,
    super::protected_runs::clear_protected_runs,
    super::{start, stop},
    gobby_core::bootstrap::{HubDatabaseBootstrap, RunMode},
    gobby_core::installed_set::promotion::generations::retention_refusal,
    gobby_core::installed_set::promotion::preflight_candidates,
    gobby_core::installed_set::promotion::release::native::{
        admit_workspace_binary_release, AdmissionRequest,
    },
    gobby_core::installed_set::promotion::release::workspace::workspace_source_identity,
    gobby_core::installed_set::promotion::release::ReleaseIdentity,
    gobby_core::installed_set::promotion::signing::{read_codesign_identity, CodesignIdentity},
    gobby_core::installed_set::promotion::stage::{
        stage_component_candidate, ComponentStageRequest,
    },
    gobby_core::installed_set::promotion::stamps::{workspace_bin_dir, WorkspaceMetadata},
    gobby_core::installed_set::promotion::swap::{
        client_alias_matches_source, swap_staged_component, ComponentSwapRequest,
    },
    gobby_core::installed_set::{self, native_bin_name, validate_identity, Identity, SET_MEMBERS},
    gobby_core::pid_file::{probe_daemon_lock, ProbeState},
    std::ffi::OsString,
    std::fmt::Write,
    std::fs,
    std::path::{Path, PathBuf},
    std::time::{Duration, SystemTime},
};

#[cfg(unix)]
mod build;
#[cfg(unix)]
mod catalog;
#[cfg(unix)]
mod promote;
#[cfg(all(test, unix))]
#[path = "cutover/tests.rs"]
mod tests;

const USAGE: &str = "Usage: gobby cutover [OPTIONS]";
const HELP: &str = concat!(
    "Usage: gobby cutover [OPTIONS]\n\n",
    "  Build and activate all schema-aware native binaries as one set.\n\nOptions:\n",
    "  --path DIRECTORY   Gobby workspace containing Cargo.toml and crates/.\n",
    "                     [default: .]\n",
    "  --allow-dirty      Build even when the schema inputs have uncommitted changes.\n",
    "  --wait             Wait for protected cron runs and unresolved session\n",
    "                     handoffs before promoting.\n",
    "  --hold-token TEXT  Token of the generation-store hold that keeps the outgoing\n",
    "                     set retained.\n",
    "  --help             Show this message and exit.\n",
);
/// The workspace's schema identity pin.
#[cfg(unix)]
const PIN: &str = "src/gobby/storage/schema_expected_identity.json";
#[cfg(unix)]
const SET_PACKAGES: [&str; 6] = [
    "-p",
    "gobby-code",
    "-p",
    "gobby-daemon",
    "-p",
    "gobby-hooks",
];
/// Built one at a time, so a gterm (Zig) failure is reported as its own.
#[cfg(unix)]
const COMPANIONS: [(&str, &[&str]); 2] = [
    ("gmcp", &["-p", "gobby-mcp"]),
    (
        "gterm",
        &["-p", "gobby-terminal", "--features", "vt-engine"],
    ),
];
#[cfg(unix)]
const PROOF_TIMEOUT: Duration = Duration::from_secs(60);
/// A waiting guard gives up by itself after 30 minutes.
#[cfg(unix)]
const HANDOFF_WAIT_TIMEOUT: Duration = Duration::from_secs(31 * 60);

/// What a cutover asks of this process and of the daemon that is running now.
#[cfg(unix)]
pub(super) trait Host {
    /// A database variable of this process. Kept out of the context, whose `Debug` would print it.
    fn variable(&self, name: &str) -> Option<OsString>;
    /// Why this caller may not activate a daemon.
    fn admission(&self) -> Option<&'static str>;
    /// Refuses while a restart-protected run is active, or waits for it.
    fn protected_runs(&self, wait: bool) -> Result<(), String>;
    fn stop(&self) -> Result<(), String>;
    fn start(&self) -> Result<(), String>;
}

#[derive(Default)]
#[cfg_attr(not(unix), allow(dead_code))]
struct Options {
    path: Option<String>,
    allow_dirty: bool,
    wait: bool,
    hold_token: Option<String>,
}

impl Options {
    fn parse(arguments: &[String]) -> Result<Self, OperatorOutput> {
        let mut options = Self::default();
        let mut positional = Vec::new();
        let mut arguments = arguments.iter().map(String::as_str);
        while let Some(argument) = arguments.next() {
            if argument == "--" {
                positional.extend(arguments.by_ref());
                break;
            }
            if !argument.starts_with('-') || argument == "-" {
                positional.push(argument);
                continue;
            }
            let (name, value) = argument
                .split_once('=')
                .map_or((argument, None), |(name, value)| (name, Some(value)));
            match name {
                "--path" | "--hold-token" => {
                    let Some(value) = value.or_else(|| arguments.next()) else {
                        return Err(usage_error(&format!(
                            "Option '{name}' requires an argument."
                        )));
                    };
                    let slot = if name == "--path" {
                        &mut options.path
                    } else {
                        &mut options.hold_token
                    };
                    *slot = Some(value.to_owned());
                }
                "--allow-dirty" | "--wait" | "--help" if value.is_some() => {
                    return Err(usage_error(&format!(
                        "Option '{name}' does not take a value."
                    )));
                }
                "--allow-dirty" => options.allow_dirty = true,
                "--wait" => options.wait = true,
                "--help" => {
                    return Err(OperatorOutput {
                        stdout: HELP.into(),
                        ..OperatorOutput::default()
                    });
                }
                _ => {
                    return Err(usage_error(&format!(
                        "No such option '{}'.",
                        escape_terminal_text(name)
                    )));
                }
            }
        }
        if positional.is_empty() {
            return Ok(options);
        }
        let label = if positional.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        Err(usage_error(&format!(
            "Got unexpected extra {label} ({})",
            escape_terminal_text(&positional.join(" "))
        )))
    }

    /// The workspace directory, as far as it exists.
    #[cfg(unix)]
    fn root(&self, context: &OperatorContext) -> PathBuf {
        let path = context.cwd.join(self.path.as_deref().unwrap_or("."));
        path.canonicalize().unwrap_or(path)
    }
}

fn usage_error(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("{USAGE}\nTry 'gobby cutover --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    #[cfg(unix)]
    {
        // Start proves its working directory as the daemon's checkout.
        let host = LiveHost::new(OperatorContext {
            cwd: options.root(context),
            ..context.clone()
        });
        let context = context.clone();
        tokio::task::spawn_blocking(move || report(cutover(&options, &context, &host)))
            .await
            .unwrap_or_else(|_| report(Err("cutover ended unexpectedly".into())))
    }
    #[cfg(not(unix))]
    {
        let _ = (options, context);
        OperatorOutput {
            exit: 1,
            stderr: "Error: Native cutover is unsupported on this platform.\n".into(),
            ..OperatorOutput::default()
        }
    }
}

#[cfg(all(test, unix))]
fn execute(arguments: &[String], context: &OperatorContext, host: &impl Host) -> OperatorOutput {
    match Options::parse(arguments) {
        Ok(options) => report(cutover(&options, context, host)),
        Err(output) => output,
    }
}

/// The set is live. What followed it into place, and why anything did not.
#[cfg(unix)]
#[derive(Default)]
struct Outcome {
    promoted: Vec<&'static str>,
    failures: Vec<(&'static str, String)>,
    warnings: Vec<String>,
}

#[cfg(unix)]
fn report(result: Result<Outcome, String>) -> OperatorOutput {
    let mut output = OperatorOutput::default();
    let mut stderr = String::new();
    match result {
        Ok(outcome) => {
            let state = if outcome.failures.is_empty() {
                "Cutover complete"
            } else {
                "Cutover set is live"
            };
            let _ = writeln!(
                output.stdout,
                "{state}: gcode, gdaemon, ghook, schema pin, and daemon agree."
            );
            if !outcome.promoted.is_empty() {
                let _ = writeln!(output.stdout, "Promoted: {}.", outcome.promoted.join(", "));
            }
            if outcome.failures.iter().all(|(name, _)| *name != "gclient") {
                output.stdout.push_str("gclient matches this build.\n");
            }
            for warning in &outcome.warnings {
                let _ = writeln!(stderr, "Warning: {warning}");
            }
            for (name, error) in &outcome.failures {
                let _ = writeln!(
                    stderr,
                    "{name} was not promoted: {error}. The daemon set is live; after resolving \
                     this, run `gobby install {name}`."
                );
            }
        }
        Err(error) => {
            output.exit = 1;
            let _ = writeln!(stderr, "Error: {error}");
        }
    }
    output.stderr = escape_terminal_multiline(&stderr).into_owned();
    output
}

/// A built artifact with the identity that its source had before the build.
#[cfg(unix)]
struct Built {
    name: &'static str,
    artifact: PathBuf,
    source: String,
}

#[cfg(unix)]
struct Build {
    set: Vec<Built>,
    /// gmcp and gterm.
    companions: Vec<Built>,
    /// gclient, or why there is none. It shares gobby-core with the set but is no part of it.
    client: Result<Built, String>,
}

#[cfg(unix)]
fn source(root: &Path, name: &str) -> Result<String, String> {
    workspace_source_identity(root, name)
        .map_err(|error| format!("refusing to promote: {name} source identity: {error}"))
}

#[cfg(unix)]
fn require_unchanged<'b>(
    root: &Path,
    built: impl IntoIterator<Item = &'b Built>,
) -> Result<(), String> {
    for Built { name, source, .. } in built {
        if workspace_source_identity(root, name).as_ref() != Ok(source) {
            return Err(format!(
                "{name}: source changed during cutover; rebuild before promotion"
            ));
        }
    }
    Ok(())
}

/// Builds the set and gclient in one Cargo run, so that gobby-core compiles once. When that run
/// fails, the set is built alone and only gclient is lost.
#[cfg(unix)]
fn build_all(root: &Path, tools: &Tools<'_>) -> Result<Build, String> {
    let sources = SET_MEMBERS
        .into_iter()
        .map(|name| Ok((name, source(root, name)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let mut shared = SET_PACKAGES.to_vec();
    shared.extend(["-p", "gobby-client"]);
    let client = source(root, "gclient").and_then(|source| {
        tools.build("release build", &shared)?;
        Ok(source)
    });
    if client.is_err() {
        tools.build("release build", &SET_PACKAGES)?;
    }
    let set: Vec<_> = sources
        .into_iter()
        .map(|(name, source)| Built {
            name,
            artifact: tools.artifact(name),
            source,
        })
        .collect();
    let missing: Vec<_> = set
        .iter()
        .filter(|built| !built.artifact.is_file())
        .map(|built| built.artifact.display().to_string())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "release build omitted required artifacts: {}",
            missing.join(", ")
        ));
    }
    let present = |name, source, label: &str| {
        let artifact = tools.artifact(name);
        if artifact.is_file() {
            Ok(Built {
                name,
                artifact,
                source,
            })
        } else {
            Err(format!("{label} omitted {}", artifact.display()))
        }
    };
    let mut companions = Vec::new();
    for (name, packages) in COMPANIONS {
        let source = source(root, name)?;
        let label = format!("{name} release build");
        tools.build(&label, packages)?;
        companions.push(present(name, source, &label)?);
    }
    Ok(Build {
        set,
        companions,
        client: client.and_then(|source| present("gclient", source, "release build")),
    })
}

/// Where promotions go, and what each of them presents.
#[cfg(unix)]
struct Target<'a> {
    root: &'a Path,
    bin_dir: &'a Path,
    hold_token: Option<&'a str>,
    signing_identity: Option<&'a CodesignIdentity>,
}

#[cfg(unix)]
impl Target<'_> {
    fn admit(&self, built: &Built) -> Result<ReleaseIdentity, String> {
        admit_workspace_binary_release(
            self.root,
            AdmissionRequest {
                name: built.name,
                candidate: &built.artifact,
                bin_dir: self.bin_dir,
                workspace: true,
                source_identity: Some(&built.source),
                hold_token: self.hold_token,
                now: SystemTime::now(),
            },
        )
    }

    /// Promotes gmcp, gterm or gclient. Answers false when the installed copy already came from
    /// this artifact, so that no needless generation is retained.
    fn component(&self, built: &Built, warnings: &mut Vec<String>) -> Result<bool, String> {
        let name = built.name;
        require_unchanged(self.root, [built])?;
        let receipt = self.admit(built)?;
        let stamp = self.bin_dir.join(format!(".{name}-source-sha256"));
        if self.bin_dir.join(native_bin_name(name)).is_file()
            && fs::read_to_string(stamp)
                .is_ok_and(|recorded| recorded.trim() == receipt.artifact_sha256)
            && (name != "gclient"
                || client_alias_matches_source(self.bin_dir, &receipt.artifact_sha256))
        {
            return Ok(false);
        }
        let staged = stage_component_candidate(
            ComponentStageRequest {
                member: name,
                source: &built.artifact,
                bin_dir: self.bin_dir,
                identity: &receipt,
            },
            self.signing_identity,
        )?;
        let report = swap_staged_component(ComponentSwapRequest {
            bin_dir: self.bin_dir,
            staged: &staged,
            hold_token: self.hold_token,
            source_commit: None,
        });
        warnings.extend(report.warnings);
        match report.failure {
            Some(failure) => Err(failure.to_string()),
            None => Ok(true),
        }
    }
}

#[cfg(unix)]
fn platform_target() -> Result<&'static str, String> {
    use std::env::consts::{ARCH, OS};
    match (OS, ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        _ => Err(format!("unsupported native binary target: {OS}/{ARCH}")),
    }
}

#[cfg(unix)]
fn workspace_pin(root: &Path) -> Result<Identity, String> {
    let read = || {
        let bytes = fs::read(root.join(PIN)).map_err(|error| error.to_string())?;
        let parsed = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        validate_identity(&parsed)
    };
    read().map_err(|error| format!("workspace schema identity pin is unreadable: {error}"))
}

/// Runs a one-shot of the candidate daemon, which answers why the cutover must not go on.
#[cfg(unix)]
fn ask_candidate(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    arguments: Vec<OsString>,
    limit: Duration,
) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not run the candidate gdaemon: {error}"))?
        .block_on(start::oneshot(daemon, context, bootstrap, arguments, limit))
        .map(drop)
}

#[cfg(unix)]
pub(super) fn prove_start(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    checkout: &Path,
    staged: bool,
    candidate_identity: Option<&str>,
) -> Result<(), String> {
    let mut proof = vec![
        "start-proof".into(),
        "--checkout".into(),
        checkout.as_os_str().to_owned(),
    ];
    if staged {
        proof.extend([OsString::from("--candidate"), daemon.as_os_str().to_owned()]);
        if let Some(identity) = candidate_identity {
            proof.extend([
                OsString::from("--expected-identity"),
                OsString::from(identity),
            ]);
        }
    }
    ask_candidate(daemon, context, bootstrap, proof, PROOF_TIMEOUT)
}

#[cfg(unix)]
pub(super) fn guard_handoffs(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    wait: bool,
) -> Result<(), String> {
    let mut guard = vec!["handoff-guard".into()];
    let (limit, remedy) = if wait {
        guard.push("--wait".into());
        (HANDOFF_WAIT_TIMEOUT, "")
    } else {
        (PROOF_TIMEOUT, "; re-run with --wait")
    };
    ask_candidate(daemon, context, bootstrap, guard, limit)
        .map_err(|error| format!("{error}{remedy}"))
}

#[cfg(unix)]
fn cutover(
    options: &Options,
    context: &OperatorContext,
    host: &impl Host,
) -> Result<Outcome, String> {
    let refuse = |error: String| format!("refusing to promote: {error}");
    if let Some(refusal) = host.admission() {
        return Err(format!("Refusing to cut over: {refusal}"));
    }
    let bootstrap_file = context.gobby_home.join("bootstrap.yaml");
    let bootstrap = gobby_core::bootstrap::private::read(&bootstrap_file)
        .map_err(|error| refuse(format!("invalid bootstrap.yaml: {error}")))?;
    if bootstrap.mode == RunMode::Node {
        return Err(start::NODE_REFUSAL.into());
    }

    let root = &options.root(context);
    if !root.join("Cargo.toml").is_file() || !root.join("crates").is_dir() {
        return Err(format!("not a Gobby workspace: {}", root.display()));
    }
    let pin_file = root.join(PIN);
    if !pin_file.is_file() {
        return Err(format!(
            "schema identity pin is missing: {}",
            pin_file.display()
        ));
    }
    // Every database that a child can name, so that no child output shows an address.
    let mut databases = vec![bootstrap.clone()];
    for name in [catalog::DATABASE, catalog::SCHEMA_TEST_DATABASE] {
        if let Some(address) = host.variable(name) {
            databases.push(HubDatabaseBootstrap {
                database_url: Some(address.to_string_lossy().into_owned()),
                ..bootstrap.clone()
            });
        }
    }
    let redact = |text: &str| {
        databases.iter().fold(text.to_owned(), |text, database| {
            start::startup_text(&text, database)
        })
    };
    let tools = Tools::new(root, context, &redact);
    if !options.allow_dirty {
        let dirty = tools.dirty_schema_inputs()?;
        if !dirty.is_empty() {
            return Err(format!(
                "refusing to build from uncommitted schema inputs: {}; commit or stash them, or \
                 pass --allow-dirty",
                dirty.join(", ")
            ));
        }
    }
    let pin = workspace_pin(root)?;
    let signing_identity = if cfg!(target_os = "macos") {
        read_codesign_identity(&bootstrap_file).map_err(|error| refuse(error.to_string()))?
    } else {
        None
    };
    let bin_dir = workspace_bin_dir(&context.bin_dir).map_err(|error| refuse(error.to_string()))?;
    let retained = || retention_refusal(&bin_dir, SystemTime::now()).map_or(Ok(()), Err);
    retained().map_err(refuse)?;
    let metadata = WorkspaceMetadata {
        install_method: "workspace-cutover",
        target: platform_target()?,
    };

    let build = build_all(root, &tools)?;

    let target = Target {
        root,
        bin_dir: &bin_dir,
        hold_token: options.hold_token.as_deref(),
        signing_identity: signing_identity.as_ref(),
    };
    let receipts = build
        .set
        .iter()
        .map(|built| target.admit(built))
        .collect::<Result<Vec<_>, _>>()
        .map_err(refuse)?;
    for built in &build.companions {
        target.admit(built).map_err(refuse)?;
    }
    let candidates = build
        .set
        .iter()
        .map(|built| (built.name.to_owned(), built.artifact.clone()))
        .collect();
    let identity = preflight_candidates(&candidates, &bin_dir, true)
        .map_err(refuse)?
        .members
        .into_iter()
        .find_map(|(name, identity)| (name == "gdaemon").then_some(identity))
        .ok_or_else(|| refuse("the candidate gdaemon has no schema identity".into()))?;
    let daemon = tools.artifact("gdaemon");
    let pin = serde_json::to_string(&pin).map_err(|error| refuse(error.to_string()))?;
    prove_start(&daemon, context, &bootstrap, root, true, Some(&pin)).map_err(refuse)?;
    host.protected_runs(options.wait).map_err(refuse)?;
    guard_handoffs(&daemon, context, &bootstrap, options.wait).map_err(refuse)?;
    // Again after the build, which spends the disk space that a generation needs.
    retained().map_err(refuse)?;
    catalog::check(&tools, &identity, host).map_err(refuse)?;
    require_unchanged(root, build.set.iter().chain(&build.companions))?;

    let stop = || {
        // The authority can be gone since the build began, and the host's stop does not ask for it.
        if let Some(refusal) = host.admission() {
            return Err(refuse(refusal.into()));
        }
        host.stop().map_err(|error| {
            refuse(format!(
                "daemon stop failed: {error}; installed binaries unchanged"
            ))
        })?;
        require_unchanged(root, &build.set).map_err(recover_start)?;
        // Nothing is promoted yet, so a refusal here gives the unchanged daemon back.
        let Some(refusal) = host.admission() else {
            return Ok(());
        };
        let refusal = refuse(refusal.into());
        host.start()
            .map_err(|error| recover_start(format!("{refusal}; {error}")))?;
        Err(format!("{refusal}; restarted the unchanged daemon"))
    };
    let start = || match installed_set::collect(&bin_dir).refusal() {
        Some(refusal) => Err(refusal),
        None => host.start(),
    };
    let warnings = promote::workspace(
        WorkspacePromotion {
            bin_dir: &bin_dir,
            members: std::array::from_fn(|index| AdmittedMember {
                artifact: &build.set[index].artifact,
                receipt: &receipts[index],
            }),
            identity: &identity,
            hold_token: target.hold_token,
            signing_identity: target.signing_identity,
            metadata: Some(&metadata),
        },
        stop,
        start,
    )?;

    let mut outcome = Outcome {
        warnings,
        ..Outcome::default()
    };
    for built in &build.companions {
        match target.component(built, &mut outcome.warnings) {
            Ok(true) => outcome.promoted.push(built.name),
            Ok(false) => {}
            Err(error) => outcome.failures.push((built.name, error)),
        }
    }
    if let Err(error) = build
        .client
        .and_then(|built| target.component(&built, &mut outcome.warnings))
    {
        outcome.failures.push(("gclient", error));
    }
    Ok(outcome)
}

/// This process and the installed daemon. Lives on a blocking thread of `runtime`.
#[cfg(unix)]
pub(super) struct LiveHost {
    context: OperatorContext,
    runtime: tokio::runtime::Handle,
}

#[cfg(unix)]
impl LiveHost {
    pub(super) fn new(context: OperatorContext) -> Self {
        Self {
            context,
            runtime: tokio::runtime::Handle::current(),
        }
    }
}

#[cfg(unix)]
fn succeeded(output: OperatorOutput) -> Result<(), String> {
    if output.exit == 0 {
        Ok(())
    } else {
        Err(output.stderr.trim().to_owned())
    }
}

#[cfg(unix)]
impl Host for LiveHost {
    fn variable(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn admission(&self) -> Option<&'static str> {
        gobby_core::activation::refusal("cutover", false)
    }

    fn protected_runs(&self, wait: bool) -> Result<(), String> {
        // Only a proven daemon gets the operator key. Stop judges every other state by itself.
        let pid_file = self.context.gobby_home.join("gobby.pid");
        if !matches!(probe_daemon_lock(&pid_file), Ok(ProbeState::Daemon)) {
            return Ok(());
        }
        let client = self.context.client().map_err(|error| error.message)?;
        let mut errors = Vec::new();
        let step = |message: &str, error: bool| {
            if error {
                errors.push(message.to_owned());
            }
        };
        if self
            .runtime
            .block_on(clear_protected_runs(&client, false, wait, step))
        {
            return Ok(());
        }
        // An unknown answer is one line. Active runs are one line each, then stop's own remedy.
        Err(match errors.as_slice() {
            [runs @ .., _] if !runs.is_empty() => {
                format!("{}; re-run with --wait", runs.join("; "))
            }
            _ => format!(
                "{}; run `gobby stop --force` first to stop the daemon anyway",
                errors.join("; ")
            ),
        })
    }

    fn stop(&self) -> Result<(), String> {
        succeeded(self.runtime.block_on(stop::run_with_admission(
            &["--wait".into()],
            &self.context,
            || None,
        )))
    }

    fn start(&self) -> Result<(), String> {
        succeeded(
            self.runtime
                .block_on(start::start(&[], &self.context, true)),
        )
    }
}
